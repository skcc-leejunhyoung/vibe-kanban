import assert from 'node:assert/strict';
import test from 'node:test';

import { createPromptHooks, issueContext } from './prompt-hooks.mjs';

const input = {
  hostId: 'host-a',
  kind: 'initial',
  prompt: 'do it',
  executor: 'CODEX',
  workspace: { id: 'w1', issueId: 'i1' },
  session: { id: 's1', name: null },
};

function harness(rules, scripts, fetchIssue = async () => ({ id: 'i1', projectId: 'p1', tags: ['vibe'] })) {
  const logs = [];
  let lookups = 0;
  let clock = 0;
  const run = createPromptHooks({
    rules: () => rules,
    runRule: async (rule, event) => scripts[rule.id](event),
    fetchIssue: async (...args) => {
      lookups += 1;
      return fetchIssue(...args);
    },
    log: async (level, message, meta) => logs.push({ level, message, meta }),
    now: () => clock,
  });
  return { run, logs, lookups: () => lookups, tick: (ms) => (clock += ms) };
}

test('only enabled prompt_hook rules run, in order, and their text is joined', async () => {
  const seen = [];
  const h = harness(
    [
      { id: 'a', enabled: true, kind: 'prompt_hook' },
      { id: 'off', enabled: false, kind: 'prompt_hook' },
      { id: 'script', enabled: true, kind: 'script' },
      { id: 'b', enabled: true, kind: 'prompt_hook' },
    ],
    {
      a: (event) => {
        seen.push(event);
        return { prepend: ' first ', append: 'one' };
      },
      b: () => ({ append: 'two' }),
    }
  );
  const answer = await h.run(input);
  assert.deepEqual(answer, { prepend: 'first', append: 'one\n\ntwo', applied: ['a', 'b'] });
  assert.equal(seen[0].type, 'prompt');
  assert.equal(seen[0].targetHostId, 'host-a');
  assert.equal(seen[0].connectorId, 'vibe-default');
  assert.deepEqual(seen[0].issue.tags, ['vibe']);
  assert.equal(h.lookups(), 1, 'the issue is looked up once per connector and cached');
});

test('no rules means no issue lookup and an empty answer', async () => {
  const h = harness([], {});
  assert.deepEqual(await h.run(input), { prepend: '', append: '', applied: [] });
  assert.equal(h.lookups(), 0);
});

test('a failing rule or lookup is logged and skipped, not fatal', async () => {
  const h = harness(
    [
      { id: 'bad', enabled: true, kind: 'prompt_hook' },
      { id: 'good', enabled: true, kind: 'prompt_hook' },
    ],
    {
      bad: () => {
        throw new Error('boom');
      },
      good: (event) => ({ append: event.issue === null ? 'no issue' : 'issue' }),
    },
    async () => {
      throw new Error('cloud down');
    }
  );
  const answer = await h.run(input);
  assert.equal(answer.append, 'no issue');
  assert.deepEqual(answer.applied, ['good']);
  assert.ok(h.logs.some((entry) => entry.message === 'prompt hook failed'));
  assert.ok(h.logs.some((entry) => entry.message === 'prompt hook issue lookup failed'));
});

test('non-string answers are ignored', async () => {
  const h = harness([{ id: 'a', enabled: true, kind: 'prompt_hook' }], {
    a: () => ({ prepend: 42, append: null }),
  });
  assert.deepEqual(await h.run(input), { prepend: '', append: '', applied: [] });
});

test('issueContext resolves tag names and keeps the raw issue', () => {
  const issue = { id: 'i1', project_id: 'p1', title: 'T', simple_id: 'JH-1', priority: 'high' };
  const context = issueContext(
    issue,
    [
      { id: 't1', name: 'vibe' },
      { id: 't2', name: 'bug' },
    ],
    [{ tag_id: 't2' }, { tag_id: 'gone' }]
  );
  assert.deepEqual(context, {
    id: 'i1',
    projectId: 'p1',
    title: 'T',
    simpleId: 'JH-1',
    priority: 'high',
    tags: ['bug'],
    data: issue,
  });
  assert.equal(issueContext(null, [], []), null);
});
