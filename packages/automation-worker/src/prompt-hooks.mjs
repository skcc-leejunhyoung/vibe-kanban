// Prompt hooks: a host asks, right before an agent turn spawns, what to add to
// the turn's prompt (POST /api/hooks/prompt). Enabled rules of kind
// `prompt_hook` run in order. Each script's `handle(event, ctx)` sees
//
//   event.kind       'initial' | 'follow_up' | 'review'
//   event.prompt     the prompt as the user (or automation) wrote it
//   event.executor   'CLAUDE_CODE', 'CODEX', ... (event.variant: profile variant)
//   event.workspace  { id, name, branch, inPlace, issueId }
//   event.session    { id, name, executor, ephemeral }
//   event.repos      [{ id, name, path, targetBranch }]
//   event.vibe       { phase, reviewSessionId } | null (no run row yet)
//   event.issue      { id, projectId, title, simpleId, priority, tags: [names], data } | null
//   event.hostId     the host about to spawn the turn
//
// and may return { prepend, append } (strings). Side effects go through ctx
// (e.g. ctx.actions.vibe.hostApi(method, '/api/...', body) on event.hostId);
// do not await calls back into the same session from here: the turn is
// waiting for this answer.

export const PROMPT_HOOK_KIND = 'prompt_hook';
const ISSUE_TTL_MS = 60_000;
// The host gives up after 6 s; leave it time to read the answer.
const BUDGET_MS = 5_000;

export function createPromptHooks({ rules, runRule, fetchIssue, log, now = Date.now }) {
  const issues = new Map();

  async function issueFor(connectorId, issueId) {
    if (!issueId) return null;
    const key = `${connectorId}:${issueId}`;
    const hit = issues.get(key);
    if (hit && now() - hit.at < ISSUE_TTL_MS) return hit.issue;
    const issue = await fetchIssue(connectorId, issueId);
    issues.set(key, { at: now(), issue });
    if (issues.size > 500) issues.delete(issues.keys().next().value);
    return issue;
  }

  return async function runPromptHooks(input) {
    const active = rules().filter((rule) => rule.enabled && rule.kind === PROMPT_HOOK_KIND);
    const answer = { prepend: '', append: '', applied: [] };
    if (!active.length) return answer;
    const deadline = now() + BUDGET_MS;
    const prepend = [];
    const append = [];
    for (const rule of active) {
      const left = deadline - now();
      if (left <= 0) {
        await log('warn', 'prompt hooks out of time', { ruleId: rule.id });
        break;
      }
      const connectorId = rule.config?.connectorId || 'vibe-default';
      try {
        const issue = await withDeadline(
          issueFor(connectorId, input?.workspace?.issueId).catch(async (error) => {
            await log('warn', 'prompt hook issue lookup failed', {
              ruleId: rule.id,
              error: error?.message || String(error),
            });
            return null;
          }),
          left
        );
        const event = {
          ...input,
          source: 'vibe',
          type: 'prompt',
          issue,
          connectorId,
          targetHostId: input?.hostId,
        };
        const out = await withDeadline(runRule(rule, event), deadline - now());
        const before = text(out?.prepend);
        const after = text(out?.append);
        if (before) prepend.push(before);
        if (after) append.push(after);
        if (before || after) answer.applied.push(rule.id);
      } catch (error) {
        await log('warn', 'prompt hook failed', {
          ruleId: rule.id,
          error: error?.message || String(error),
        });
      }
    }
    answer.prepend = prepend.join('\n\n');
    answer.append = append.join('\n\n');
    return answer;
  };
}

/** Tag names of an issue from the cloud's tag list and the issue's tag links. */
export function issueContext(issue, tags, issueTags) {
  if (!issue?.id) return null;
  const names = new Map((tags || []).map((tag) => [tag.id, tag.name]));
  return {
    id: issue.id,
    projectId: issue.project_id ?? null,
    title: issue.title ?? null,
    simpleId: issue.simple_id ?? null,
    priority: issue.priority ?? null,
    tags: (issueTags || []).map((link) => names.get(link.tag_id)).filter(Boolean),
    data: issue,
  };
}

function text(value) {
  return typeof value === 'string' ? value.trim() : '';
}

function withDeadline(promise, ms) {
  let timer;
  const timeout = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error('prompt hook timed out')), Math.max(0, ms));
  });
  return Promise.race([Promise.resolve(promise), timeout]).finally(() => clearTimeout(timer));
}
