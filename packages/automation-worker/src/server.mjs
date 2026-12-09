import { createNotificationRouting } from './notification-routing.mjs';
import { createPromptHooks, issueContext } from './prompt-hooks.mjs';
import { RULES, TRIAGE_VERSION, createTriage, isCandidate, pruneJournal } from './autopilot-triage.mjs';
import {
  GithubBudgetLow,
  checkGithubBudget,
  collectReconciliation,
  reconcileAutopilot,
  reconciliationProjects,
  validateReconciliationScope,
} from './autopilot-reconcile.mjs';
import {
  githubReviewRepositories,
  githubReviewProjectMap,
  githubReviewProjectId,
  githubReviewIssueId,
  githubReviewRuleVersion,
  searchGithubPrs,
  reconcileGithubReviewPrs,
} from './github-review-prs.mjs';
import http from 'node:http';
import { promises as fs } from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import {
  isNotifiableReview,
  mapWithConcurrency,
  PR_HEALTH_QUERY,
  prHealthSearchQuery,
  prHealthSignals,
  recentlyUpdatedPrs,
  reviewActivity,
} from './github-pr-activity.mjs';
import {
  adoptLinkedGithubIssueMapEntries,
  assertGithubIssueProject,
  backfillLegacyGithubIssueLinks,
  decideGithubMilestoneSync,
  decideGithubParentSync,
  decideGithubProjectStatusSync,
  ensureGithubIssueForLink,
  githubIssueMapBackfillEntries,
  githubIssuePollSince,
  githubIssueSyncVibeConnectorId,
  githubMilestoneMetaDiffers,
  markGithubIssueSeen,
  normalizeOptionalTimestamp,
  planCommentSync,
  runSingleFlight,
  retryPendingGithubIssueLinkOperations,
  selectGithubImportCandidates,
  selectGithubPollCandidates,
  shouldReconcileGithubIssueLink,
  shouldReconcileGithubIssues,
  shouldRunGithubIssueSyncRule,
  shouldSyncGithubProjectStatus,
  withCommentMarker,
  withGithubIssueMarker,
  withoutCommentMarker,
  withoutGithubIssueMarker,
} from './github-issue-sync.mjs';
import {
  loadGithubProjectIssues,
  loadGithubProjectsMetadata,
} from './github-projects.mjs';
import {
  canConfirmGithubParentRemoval,
  fetchGithubIssueParent,
  GITHUB_ISSUE_NODES_QUERY,
  githubIssueLinkKey,
  githubIssueLinkRelocation,
  githubIssueParentKey,
  githubIssueRepository,
  githubIssueRepositoriesShareOwner,
  githubRepositoryMoves,
  parseGithubIssueNodes,
  updateGithubIssueParent,
} from './github-sub-issues.mjs';
import {
  retryPendingPullRequestLinkOperations,
  selectPullRequestLinkForProject,
} from './pull-request-links.mjs';
import { randomUUID, createHash, timingSafeEqual } from 'node:crypto';
import {
  automationEventKey,
  eventMatchesRoutine,
  isIndeterminateActionError,
  normalizeRoutine,
  pruneAutomationState,
  recoverInterruptedAutomationState,
  redactEvent,
  routineRunTrigger,
  routineEventKey,
  scheduleOccurrence,
  validateRoutineScope,
} from './routines.mjs';
import { fetchWithRetry, withGithubConditionalGet } from './fetch-retry.mjs';
import { createArtifactChannels } from './artifact-channels.mjs';
import {
  DEFAULT_KINDS,
  kindMatches,
  createCoalescer,
  retryExhaustedEvent,
  reviewRequestedEvent,
  prHealthEvent,
  carriesRetryExhausted,
  deliversToAutopilot,
  journalEventToWorkerEvent,
  renderPromptTemplate,
  sanitizeNotificationEvent,
} from './vibe-events.mjs';
import {
  VIBE_FLOW_DEFAULTS,
  VIBE_FLOW_KINDS,
  decideVibe,
  finishFor,
  forArchivedWorkspace,
  needsFinish,
  stalledReason,
  vibeFlowSettings,
  vibeStepRequest,
} from './vibe-flow.mjs';

// Every worker call (GitHub, Vibe remote, token endpoint, Slack) shares one
// timeout/retry policy; shadowing the global keeps the call sites unchanged.
// GitHub GETs are also made conditional so unchanged reads are rate-limit free.
// One periodic reconciliation alone re-reads ~750 PRs and review pages; the
// cache holds that plus the issue and PR syncs so a quiet round stays free.
const fetch = withGithubConditionalGet(
  (url, options) => fetchWithRetry(url, options),
  { maxEntries: 4000 }
);

const PORT = Number(process.env.PORT || 8787);
const DATA_DIR = process.env.AUTOMATION_DATA_DIR || path.resolve('data');
const STATE_PATH = path.join(DATA_DIR, 'state.json');
const AUTOPILOT_TRIAGE_PATH = path.join(DATA_DIR, 'autopilot-triage.json');
const LOG_PATH = path.join(DATA_DIR, 'logs.json');
const ADMIN_TOKEN = process.env.ADMIN_TOKEN || '';
const MAX_LOGS = 500;
const HOUR_MS = 3600000;
// Cap request bodies so an authenticated client can't exhaust memory with one
// giant POST (the only writes are connector/rule edits, which stay tiny).
const MAX_BODY_BYTES = 4 * 1024 * 1024; // fits 1 MB artifact data plus event envelope
// Rules run as trusted code (node:vm is NOT a security sandbox), so ADMIN_TOKEN
// is the real access control. There is no unauthenticated mode: a tokenless
// server would let any local webpage (CSRF) create and run a rule, i.e. execute
// code on the host. Fail closed — refuse to boot without a token.
if (!ADMIN_TOKEN && !process.argv.includes('--self-test')) {
  console.error(
    'ADMIN_TOKEN is required; refusing to start. Set one (e.g. ADMIN_TOKEN=$(openssl rand -hex 32)) and restart.'
  );
  process.exit(1);
}
const HOST = process.env.HOST || '0.0.0.0';
const RULE_TIMEOUT_MS = Number(process.env.RULE_TIMEOUT_MS || 10000);
const AUTOPILOT_PERIODIC_RECONCILE =
  process.env.AUTOPILOT_PERIODIC_RECONCILE === 'true' &&
  !process.argv.includes('--self-test');
// Keep a shared GitHub API reserve for interactive review sessions.
const AUTOPILOT_GITHUB_RESERVE = Number(process.env.AUTOPILOT_GITHUB_RESERVE || 1500);
// off | shadow (record decisions, deliver as before) | active (apply them).
const AUTOPILOT_TRIAGE = process.argv.includes('--self-test')
  ? 'off'
  : ['shadow', 'active'].includes(process.env.AUTOPILOT_TRIAGE)
    ? process.env.AUTOPILOT_TRIAGE
    : 'off';
// A rule that throws (e.g. the Vibe issue create failed) drops its event into a
// retry queue instead of being lost. Each poll re-attempts due items with
// exponential backoff up to RETRY_MAX_ATTEMPTS; after that the item is marked
// "exhausted" and only retried when an operator manually triggers it.
const RETRY_MAX_ATTEMPTS = Math.max(
  1,
  Number(process.env.RETRY_MAX_ATTEMPTS || 5)
);
const RETRY_BASE_DELAY_MS = Math.max(
  1000,
  Number(process.env.RETRY_BASE_DELAY_MS || 60000)
);
const RETRY_MAX_DELAY_MS = Math.max(
  RETRY_BASE_DELAY_MS,
  Number(process.env.RETRY_MAX_DELAY_MS || 3600000)
);

const defaultRuleScript = `async function handle(event, ctx) {
  if (event.source !== 'slack' || event.type !== 'message') return;

  const match = event.text.match(/^#issue\\s+([^|\\n]+)(?:\\s*\\|\\s*([\\s\\S]+))?/);
  if (!match) return;

  const title = match[1].trim();
  const body = (match[2] || '').trim();
  const description = [
    body,
    '---',
    'Created from Slack',
    'Channel: ' + event.channelId,
    'Message ts: ' + event.ts,
    event.permalink ? 'Link: ' + event.permalink : null,
  ].filter(Boolean).join('\\n');

  await ctx.actions.vibe.createIssue('vibe-default', {
    title,
    description,
  });
}`;

const defaultGithubRuleScript = `async function handle(event, ctx) {
  if (event.source !== 'github' || (event.type !== 'issue' && event.type !== 'pr')) return;

  const title = event.title;
  const cleanBody = (event.body || '').replace(/<!--[^]*?-->/g, '').trim();
  const description = cleanBody || null;

  await ctx.actions.vibe.createIssue('vibe-default', {
    title: title,
    description: description,
    sourceKey: event.repo + '#' + event.number,
    parentKey: event.parentNumber ? (event.repo + '#' + event.parentNumber) : null,
    tags: event.type === 'pr' ? ['review'] : [],
  });
}`;

const defaultGithubPrCommentRuleScript = `async function handle(event, ctx) {
  if (event.source !== 'github' || event.type !== 'pr_comment') return;

  await ctx.actions.vibe.notifyPullRequestComment('vibe-default', {
    pullRequestUrl: event.pullRequestUrl,
    pullRequestNumber: event.number,
    pullRequestTitle: event.title,
    actorName: event.user || 'Someone',
    commentPreview: (event.body || '').slice(0, 240),
    commentUrl: event.url,
  });
}`;

const defaultState = {
  // Master switch. When false, scheduleAll() installs no poll timers, so the
  // worker stays up (and configurable from the Vibe Kanban settings page) but
  // does no polling/rule work. This is the "turn the worker off" control in the UI.
  enabled: true,
  connectors: [
    {
      id: 'slack-default',
      name: 'Slack channel polling',
      type: 'slack',
      enabled: false,
      config: {
        token: '',
        channelId: '',
        intervalSeconds: 60,
        cursorTs: '0',
        limit: 25,
      },
    },
    {
      id: 'vibe-default',
      name: 'Vibe Kanban issue creator',
      type: 'vibe_kanban',
      enabled: false,
      config: {
        baseUrl: '',
        tokenUrl: '',
        bearerToken: '',
        projectId: '',
        statusId: '',
        hostBridges: {},
      },
    },
    {
      id: 'github-default',
      name: 'GitHub issue poller',
      type: 'github',
      enabled: false,
      config: {
        token: '',
        owner: '',
        repo: '',
        filter: 'assigned',
        state: 'open',
        intervalSeconds: 60,
        cursorTs: '',
        seenIds: [],
        limit: 50,
        includePullRequests: false,
        reviewPrs: false,
        notifyPrComments: true,
        prCommentCursorTs: '',
        seenPrCommentIds: [],
        backfill: false,
      },
    },
  ],
  rules: [
    {
      id: 'slack-issue-to-vibe',
      name: 'Slack #issue -> Vibe Kanban issue',
      enabled: true,
      script: defaultRuleScript,
    },
    {
      id: 'github-issue-to-vibe',
      name: 'GitHub assigned issue -> Vibe Kanban issue',
      enabled: true,
      kind: 'github_issue_sync',
      config: {
        githubConnectorId: 'github-default',
        vibeConnectorId: 'vibe-default',
        githubProjectId: '',
        includeIssuesFromOtherRepositories: false,
        githubStatusFieldId: '',
        statusMappings: [],
        fields: { title: true, description: true, status: true },
      },
      script: defaultGithubRuleScript,
    },
    {
      id: 'github-pr-comment-notification',
      name: 'GitHub related PR comment -> Vibe notification',
      enabled: true,
      script: defaultGithubPrCommentRuleScript,
    },
    {
      // The next step of every vibe-tagged run, on every host the Vibe
      // connector bridges. `projects` maps a cloud project id to its finish.
      id: 'vibe-flow',
      name: 'Vibe flow: next step of vibe-tagged runs',
      enabled: true,
      kind: 'vibe_flow',
      config: structuredClone(VIBE_FLOW_DEFAULTS),
      script: '',
    },
  ],
  retryQueue: [],
  routines: [],
  routineRuns: [],
  routineOccurrences: {},
  routineIdempotency: {},
  routineClaims: {},
  routineQueuedPrompts: {},
  routineOrigins: {},
  pendingRoutineEvents: [],
  routineDeadlines: [],
  githubIssueLinkOperations: [],
  pullRequestLinkOperations: [],
  eventReceipts: {},
  // routineId -> coalescer snapshot { events, firstAt, lastFlushAt, flushes }
  routineBuffers: {},
};

let state = structuredClone(defaultState);
let logs = [];
const timers = new Map();
const POLLABLE_TYPES = new Set(['slack', 'github', 'vibe_events']);
// Caches accessed during the initial poll/rule runs that bootstrap() kicks off,
// declared before `await bootstrap()` to avoid a temporal-dead-zone access.
const githubLoginCache = new Map();
const githubActivityWrites = new Set();
const GITHUB_ACTIVITY_OVERLAP_MS = 5 * 60 * 1000;
const vibeTokenCache = new Map();
const vibeTokenInflight = new Map();
// One in-flight poll per connector. This is used during bootstrap's initial
// scheduleAll() call, so it must be initialized before bootstrap starts.
const pollInFlight = new Map();
const connectorSaves = new Map();
// connectorId -> start time of the last issue-sync round (see
// shouldReconcileGithubIssues). In memory only, so a restart syncs at once.
const githubIssueSyncLastRunAt = new Map();
// connectorId -> running issue sync, which runs beside the polls (see
// startGithubIssueSync).
const githubIssueSyncInFlight = new Map();
// Retry-queue item ids currently being executed, so an overlapping manual
// trigger and poll-driven pass never run the same item (and its side effect)
// twice.
const retryInFlight = new Set();
const routineInFlight = new Set();
const routineHostInFlight = new Set();
// Routines with `coalesce` buffer their matching events here and run once per
// flush (see flushCoalescedRoutine). Declared before bootstrap like the caches.
const notificationRouting = createNotificationRouting({
  instanceId: randomUUID(),
  api(routine, method, path, input, onHost, meta, canSend) {
    const { connector, bridge } = autopilotTarget(routine);
    return vibeApi(
      connector,
      method,
      path,
      input,
      onHost ? bridge.baseUrl : undefined,
      meta,
      undefined,
      canSend,
    );
  },
});
const notificationRoutingTicks = new Map();
function reconcileNotificationRouting() {
  return Promise.all((state.routines || []).filter(deliversToAutopilot).map((routine) => {
    if (notificationRoutingTicks.has(routine.id)) return notificationRoutingTicks.get(routine.id);
    const tick = (async () => {
      const { connector, bridge } = autopilotTarget(routine);
      const eventConnector = state.connectors.find(
        (c) =>
          c.enabled &&
          c.type === 'vibe_events' &&
          String(c.config?.vibeConnectorId || 'vibe-default') === connector.id &&
          (!routine.trigger.connectorId || c.id === routine.trigger.connectorId),
      );
      let enabled =
        state.enabled !== false &&
        routine.enabled &&
        connector.enabled &&
        Boolean(eventConnector) &&
        Boolean(bridge?.baseUrl) &&
        routine.trigger?.type === 'vk_event' &&
        kindMatches('cloud.notification', routine.trigger.kinds) &&
        kindMatches('cloud.notification', eventConnector?.config?.kinds);
      if (enabled) {
        const host = await vibeApi(
          connector,
          'GET',
          '/api/automation-actions/status',
          undefined,
          bridge.baseUrl,
        );
        autopilotPresence.delete(routine.action.targetHostId);
        enabled =
          host?.notificationProtocol === 2 &&
          host.hostId === routine.action.targetHostId &&
          (await autopilotActive(routine));
      }
      await notificationRouting.register(routine, ['cloud.notification'], enabled);
      if (!enabled) return;
      for (const event of await notificationRouting.recover(routine)) {
        event.connectorId = eventConnector.id;
        if (
          !eventMatchesRoutine(routine, event) ||
          !(await routineConditionMatches(routine, event))
        ) {
          await notificationRouting.release(routine, event);
          continue;
        }
        await dispatchRoutineEvent(event, routine);
      }
    })().catch(error => log('warn', 'notification routing reconciliation failed', {
      routineId: routine.id, error: errorMessage(error),
    })).finally(() => notificationRoutingTicks.delete(routine.id));
    notificationRoutingTicks.set(routine.id, tick);
    return tick;
  }));
}

const routineCoalescer = createCoalescer({
  onFlush: (routineId, batch) => flushCoalescedRoutine(routineId, batch),
  onChange: async (routineId, snapshot) => {
    state.routineBuffers[routineId] = snapshot;
    await persistState();
  },
  // The interval or hourly hold would outlast the alert's handoff deadline, so
  // the user gets it now instead of after the server's fallback.
  onExpire: async (routineId, events) => {
    const routine = state.routines.find((item) => item.id === routineId);
    if (routine) await releaseClaimedNotifications(routine, { events });
    await log('info', 'held alerts returned to the user before their handoff deadline', {
      routineId,
      count: events.length,
    });
  },
  onError: (error) =>
    log('error', 'coalesced routine run failed', { error: errorMessage(error) }),
});
// Whether a host's Autopilot was active at the last look (see autopilotActive).
const autopilotPresence = new Map();
const eventInFlight = new Map();
const githubIssueLinkInFlight = new Map();
// ponytail: keep comment snapshots in memory; use an indexed persistent store
// if discussions outgrow worker memory. Restart/reset deliberately does a full read.
const githubCommentSyncCache = new Map();
let logsDirty = false;
let logFlushTimer = null;
let writeQueue = Promise.resolve();
let autopilotWriteQueue = Promise.resolve();
let autopilotTriageJournal = {};
// Autopilot sessions per Vibe connector, refreshed at most once a minute.
const autopilotSessionCache = new Map();
const triageResolverCache = new Map();
let artifactChannels = createArtifactChannels({ state, persist: () => persistState(true), runRule });
const runPromptHooks = createPromptHooks({
  rules: () => state.rules,
  runRule,
  fetchIssue: fetchPromptHookIssue,
  log,
});

if (process.argv.includes('--self-test')) {
  await testGithubIssueReconcile();
} else {
  await bootstrap();

  const server = http.createServer(async (req, res) => {
    try {
      await route(req, res);
    } catch (error) {
      const status = Number(error?.statusCode) || 500;
      await log('error', 'request failed', {
        error: errorMessage(error),
        url: sanitizeUrl(req.url),
      });
      sendJson(res, status, {
        error: status === 413 ? 'payload too large' : 'internal server error',
      });
    }
  });

  server.listen(PORT, HOST, () => {
    console.log(`automation worker listening on http://${HOST}:${PORT}`);
  });
}

async function bootstrap() {
  await fs.mkdir(DATA_DIR, { recursive: true });
  state = await readJson(STATE_PATH, defaultState);
  logs = await readJson(LOG_PATH, []);
  ensureDefaults();
  pruneAutomationState(state);
  // The decision journal is evidence, not delivery state: an unreadable one restarts empty.
  autopilotTriageJournal = await readJson(AUTOPILOT_TRIAGE_PATH, {}).catch(() => ({}));
  await restoreInterruptedRoutineRuns();
  artifactChannels = createArtifactChannels({ state, persist: () => persistState(true), runRule });
  for (const snapshot of Object.values(state.routineBuffers)) for (const event of snapshot.events || []) notificationRouting.restore(event);
  for (const item of [...state.pendingRoutineEvents,...state.retryQueue]) notificationRouting.restore(item.event || {});
  restoreRoutineBuffers();
  await persistState();
  scheduleAll();
  restoreRoutineDeadlines();
  await drainPendingRoutineEvents();
}

function ensureDefaults() {
  if (typeof state.enabled !== 'boolean') state.enabled = true;
  state.connectors ||= [];
  state.rules ||= [];
  state.retryQueue ||= [];
  state.routines ||= [];
  state.routineRuns ||= [];
  state.routineOccurrences ||= {};
  state.routineIdempotency ||= {};
  state.routineClaims ||= {};
  state.autopilotTriage ||= { legacy: null, enabledRules: [] };
  state.autopilotTriage.enabledRules ||= [];
  state.routineQueuedPrompts ||= {};
  state.routineOrigins ||= {};
  state.pendingRoutineEvents ||= [];
  state.routineDeadlines ||= [];
  state.githubIssueLinkOperations ||= [];
  state.pullRequestLinkOperations ||= [];
  state.eventReceipts ||= {};
  state.routineBuffers ||= {};
  for (const connector of defaultState.connectors) {
    if (!state.connectors.some((item) => item.id === connector.id)) {
      state.connectors.push(structuredClone(connector));
    }
  }
  for (const rule of defaultState.rules) {
    const existing = state.rules.find((item) => item.id === rule.id);
    if (!existing) {
      state.rules.push(structuredClone(rule));
    } else if (rule.kind === 'github_issue_sync' && !existing.kind) {
      existing.kind = rule.kind;
      existing.config = structuredClone(rule.config);
    }
  }
  recoverInterruptedAutomationState(state);
}

async function route(req, res) {
  const url = new URL(
    req.url || '/',
    `http://${req.headers.host || 'localhost'}`
  );
  // Health probe for container orchestration. No auth: it exposes no state and
  // must answer before the admin token is wired up downstream.
  if (url.pathname === '/health' && req.method === 'GET') {
    sendJson(res, 200, { ok: true });
    return;
  }

  // The worker no longer ships its own web UI — it is configured from the Vibe
  // Kanban settings page, which proxies the /api/* routes below. Root just
  // points there instead of serving an editor.
  if (url.pathname === '/' && req.method === 'GET') {
    sendJson(res, 200, {
      service: 'vibe-automation-worker',
      managedBy: 'Vibe Kanban settings',
    });
    return;
  }

  if (!url.pathname.startsWith('/api/')) {
    sendJson(res, 404, { error: 'not found' });
    return;
  }

  if (!isAuthorized(req)) {
    sendJson(res, 401, { error: 'unauthorized' });
    return;
  }

  if (url.pathname === '/api/autopilot/triage' && req.method === 'GET') {
    const since = Date.parse(url.searchParams.get('since') || '') || 0;
    const legacy = state.autopilotTriage?.legacy;
    sendJson(res, 200, {
      mode: AUTOPILOT_TRIAGE,
      enabledRules: state.autopilotTriage?.enabledRules || [],
      legacy: legacy
        ? {
            importedAt: legacy.importedAt,
            executions: legacy.executions.length,
            workspaces: legacy.workspaces.length,
          }
        : null,
      entries: Object.entries(autopilotTriageJournal)
        .filter(([, entry]) => Date.parse(entry.at) >= since)
        .map(([id, entry]) => ({ id, ...entry })),
    });
    return;
  }

  if (url.pathname === '/api/autopilot/triage' && req.method === 'PUT') {
    const input = await readBodyJson(req);
    const uuid = /^[0-9a-f]{8}-([0-9a-f]{4}-){3}[0-9a-f]{12}$/i;
    const ids = (value) =>
      Array.isArray(value) && value.every((id) => typeof id === 'string' && uuid.test(id))
        ? [...new Set(value.map((id) => id.toLowerCase()))]
        : null;
    const next = { ...state.autopilotTriage };
    if (input?.legacy !== undefined) {
      const executions = ids(input.legacy?.executions);
      const workspaces = ids(input.legacy?.workspaces);
      if (!executions || !workspaces)
        return sendJson(res, 400, { error: 'legacy needs executions and workspaces UUID arrays' });
      next.legacy = { importedAt: new Date().toISOString(), executions, workspaces };
    }
    if (input?.enabledRules !== undefined) {
      if (
        !Array.isArray(input.enabledRules) ||
        !input.enabledRules.every((rule) => Object.hasOwn(RULES, rule))
      )
        return sendJson(res, 400, { error: 'unknown triage rule' });
      next.enabledRules = [...new Set(input.enabledRules)];
    }
    state.autopilotTriage = next;
    await persistState(true);
    await log('info', 'autopilot triage updated', {
      legacy: next.legacy
        ? { executions: next.legacy.executions.length, workspaces: next.legacy.workspaces.length }
        : null,
      enabledRules: next.enabledRules,
    });
    sendJson(res, 200, { ok: true });
    return;
  }

  const verifyingAudit = url.pathname === '/api/autopilot/reconcile/verify-audit';
  if ((url.pathname === '/api/autopilot/reconcile' || verifyingAudit) && req.method === 'POST') {
    if (!AUTOPILOT_PERIODIC_RECONCILE || !state.enabled)
      return sendJson(res, 409, { error: 'periodic reconciliation is disabled' });
    const input = await readBodyJson(req);
    if (verifyingAudit !== (input?.verifyAuditFingerprint !== undefined))
      return sendJson(res, 400, { error: 'invalid audit verification request' });
    try {
      sendJson(res, 200, await reconcileRoutineAutopilot(input));
    } catch (error) {
      if (error instanceof GithubBudgetLow) {
        log('warn', 'autopilot reconciliation deferred', {
          remaining: error.remaining,
          reserve: error.reserve,
        });
        return sendJson(res, 200, {
          status: 'deferred',
          reason: 'github_budget_low',
          remaining: error.remaining,
          reserve: error.reserve,
          retryAt: error.retryAt,
        });
      }
      log('warn', 'autopilot reconciliation failed', {
        error: errorMessage(error),
      });
      sendJson(res, 503, {
        status: 'error',
        changed: true,
        errors: ['reconciliation_incomplete'],
      });
    }
    return;
  }

  if ((url.pathname === '/api/artifact-channels' || url.pathname.startsWith('/api/artifact-channels/')) && ['POST', 'DELETE'].includes(req.method)) {
    const input = req.method === 'POST' ? await readBodyJson(req) : null;
    try {
      const parts = url.pathname.split('/').filter(Boolean);
      let result;
      if (req.method === 'DELETE') {
        if (parts.length !== 3) return sendJson(res, 404, { error: 'not found' });
        result = await artifactChannels.remove(parts[2]);
      }
      else if (parts.length === 2) result = await artifactChannels.configure(input);
      else if (parts.length === 4 && parts[3] === 'describe')
        result = await artifactChannels.describe(parts[2], input.scope, input.workspace_epoch);
      else if (parts.length === 4 && parts[3] === 'transfer')
        result = await artifactChannels.transfer(parts[2], input);
      else if (parts.length === 4 && parts[3] === 'inspect')
        result = await artifactChannels.inspect(parts[2], input.scope);
      else if (parts.length === 4 && parts[3] === 'move-drawer')
        result = await artifactChannels.moveDrawer(parts[2], input);
      else if (parts.length === 4 && parts[3] === 'snapshot')
        result = await artifactChannels.snapshot(parts[2], input.scope, input.version, input.binding_id, input.request_id);
      else if (parts.length === 4 && parts[3] === 'request')
        result = await artifactChannels.request(parts[2], input);
      else return sendJson(res, 404, { error: 'not found' });
      sendJson(res, 200, result);
    } catch (error) {
      sendJson(res, error.statusCode || 503, { error: error.statusCode ? error.message : 'Artifact automation unavailable' });
    }
    return;
  }

  if (url.pathname === '/api/state' && req.method === 'GET') {
    sendState(res);
    return;
  }

  // Master on/off switch (the "disable the worker" control in the settings UI).
  // Off leaves the worker running but installs no poll timers (see scheduleAll).
  if (url.pathname === '/api/settings' && req.method === 'PATCH') {
    const patch = await readBodyJson(req);
    if ('enabled' in patch) state.enabled = Boolean(patch.enabled);
    await persistState();
    scheduleAll();
    await log('info', 'worker settings updated', { enabled: state.enabled });
    sendState(res);
    return;
  }

  if (url.pathname === '/api/logs' && req.method === 'GET') {
    sendJson(res, 200, logs);
    return;
  }

  if (url.pathname === '/api/routines' && req.method === 'POST') {
    const input = await readBodyJson(req);
    const routine = normalizeRoutine({ ...input, id: input.id || randomUUID() });
    const index = state.routines.findIndex((item) => item.id === routine.id);
    if (index >= 0) state.routines[index] = routine;
    else state.routines.push(routine);
    await persistState();
    sendState(res);
    return;
  }

  if (url.pathname.startsWith('/api/routines/') && url.pathname.endsWith('/run') && req.method === 'POST') {
    const id = decodeURIComponent(url.pathname.split('/').at(-2) || '');
    const routine = state.routines.find((item) => item.id === id);
    if (!routine) throw new Error(`routine not found: ${id}`);
    sendJson(res, 200, await runRoutine(routine, { source: 'manual', type: 'manual', id: randomUUID() }, `manual:${randomUUID()}`));
    return;
  }

  if (url.pathname.startsWith('/api/routines/') && req.method === 'DELETE') {
    const id = decodeURIComponent(url.pathname.split('/').pop() || '');
    removeRoutine(id);
    pruneAutomationState(state);
    await persistState();
    sendState(res);
    return;
  }

  // A dedicated path makes older workers reject cleanup instead of acknowledging an unknown event.
  if (url.pathname === '/api/artifact-lifecycle' && req.method === 'POST') {
    await artifactChannels.cleanupScope(await readBodyJson(req));
    sendJson(res, 202, { ok: true });
    return;
  }

  if (url.pathname === '/api/events' && req.method === 'POST') {
    const event = await readBodyJson(req);
    if (!event.id || !event.type) throw new Error('event id and type are required');
    const normalizedEvent = { ...event, source: event.source || 'vibe' };
    const key = automationEventKey(normalizedEvent);
    const receipt = state.eventReceipts[key];
    if (receipt) {
      sendJson(res, 202, { ok: true, duplicate: true, status: receipt.status });
      return;
    }
    const existing = eventInFlight.get(key);
    if (existing) await existing;
    else {
      const run = processAutomationEvent(key, normalizedEvent).finally(() =>
        eventInFlight.delete(key)
      );
      eventInFlight.set(key, run);
      await run;
    }
    sendJson(res, 202, { ok: true });
    return;
  }

  if (url.pathname === '/api/connectors' && req.method === 'POST') {
    const connector = normalizeConnector(await readBodyJson(req));
    await saveConnectorAfterPoll(connector.id, () => upsertConnector(connector));
    scheduleAll();
    await log('info', 'connector saved', {
      id: connector.id,
      type: connector.type,
    });
    sendState(res);
    return;
  }

  if (url.pathname.startsWith('/api/connectors/') && req.method === 'DELETE') {
    const id = decodeURIComponent(url.pathname.split('/').pop() || '');
    await saveConnectorAfterPoll(id, () => {
      state.connectors = state.connectors.filter((connector) => connector.id !== id);
      githubLoginCache.delete(id);
    });
    scheduleAll();
    await log('info', 'connector deleted', { id });
    sendState(res);
    return;
  }

  if (url.pathname.startsWith('/api/connectors/') && req.method === 'PATCH') {
    const id = decodeURIComponent(url.pathname.split('/').pop() || '');
    const patch = await readBodyJson(req);
    await saveConnectorAfterPoll(id, () => applyConnectorPatch(findConnector(id), patch));
    scheduleAll();
    await log('info', 'connector updated', {
      id,
      patch: Object.keys(patch || {}),
    });
    sendState(res);
    return;
  }

  if (url.pathname === '/api/rules' && req.method === 'POST') {
    const rule = await readBodyJson(req);
    upsertRule(rule);
    await persistState();
    await log('info', 'rule saved', { id: rule.id });
    sendState(res);
    return;
  }

  if (url.pathname.startsWith('/api/rules/') && req.method === 'DELETE') {
    const id = decodeURIComponent(url.pathname.split('/').pop() || '');
    state.rules = state.rules.filter((rule) => rule.id !== id);
    await persistState();
    await log('info', 'rule deleted', { id });
    sendState(res);
    return;
  }

  if (url.pathname.startsWith('/api/rules/') && req.method === 'PATCH') {
    const id = decodeURIComponent(url.pathname.split('/').pop() || '');
    const patch = await readBodyJson(req);
    const rule = findRule(id);
    applyRulePatch(rule, patch);
    await persistState();
    await log('info', 'rule updated', { id, patch: Object.keys(patch || {}) });
    sendState(res);
    return;
  }

  if (url.pathname.startsWith('/api/poll/') && req.method === 'POST') {
    const id = decodeURIComponent(url.pathname.split('/').pop() || '');
    const result = await pollConnector(id, true);
    sendJson(res, 200, result);
    return;
  }

  if (url.pathname === '/api/github/projects' && req.method === 'GET') {
    const connector = findConnector(
      String(url.searchParams.get('connectorId') || '')
    );
    sendJson(res, 200, await githubProjectsMetadata(connector));
    return;
  }

  if (url.pathname === '/api/github/issues/link' && req.method === 'POST') {
    sendJson(res, 200, await linkGithubIssue(await readBodyJson(req)));
    return;
  }

  if (url.pathname === '/api/hooks/prompt' && req.method === 'POST') {
    sendJson(res, 200, await runPromptHooks(await readBodyJson(req)));
    return;
  }

  if (url.pathname === '/api/test-event' && req.method === 'POST') {
    const event = await readBodyJson(req);
    await runRules(event);
    if (event.id && event.type) await dispatchRoutineEvent(event);
    sendJson(res, 200, { ok: true });
    return;
  }

  if (url.pathname === '/api/retry-queue' && req.method === 'GET') {
    sendJson(res, 200, state.retryQueue || []);
    return;
  }

  // Manual retry trigger. Body: { connectorId?, includeExhausted? }. Forces all
  // matching items now (ignoring backoff); set includeExhausted to also re-try
  // items that already hit the attempt cap — i.e. register the leftover misses.
  if (url.pathname === '/api/retry-queue/process' && req.method === 'POST') {
    const body = await readBodyJson(req).catch(() => ({}));
    const result = await processRetryQueue({
      connectorId: body?.connectorId || null,
      includeExhausted: Boolean(body?.includeExhausted),
      force: true,
    });
    await log('info', 'retry queue processed (manual)', {
      includeExhausted: Boolean(body?.includeExhausted),
      ...result,
    });
    sendJson(res, 200, result);
    return;
  }

  if (url.pathname.startsWith('/api/retry-queue/') && req.method === 'DELETE') {
    const id = decodeURIComponent(url.pathname.split('/').pop() || '');
    const before = (state.retryQueue || []).length;
    removeRetryItem(id);
    if ((state.retryQueue || []).length !== before) {
      await persistState();
      await log('info', 'retry item discarded', { retryId: id });
    }
    sendJson(res, 200, {
      ok: true,
      remaining: (state.retryQueue || []).length,
    });
    return;
  }

  sendJson(res, 404, { error: 'not found' });
}

// Token is accepted only via the Authorization header — never a query string,
// which would leak into browser history, proxy access logs, and Referer headers.
function isAuthorized(req) {
  const header = req.headers.authorization || '';
  const token = header.startsWith('Bearer ') ? header.slice(7) : '';
  return safeEqual(token, ADMIN_TOKEN);
}

// Constant-time token comparison. Hash both sides first so a length mismatch
// can't short-circuit (timingSafeEqual requires equal-length buffers) and the
// token length isn't leaked through timing.
function safeEqual(a, b) {
  const ha = createHash('sha256').update(String(a)).digest();
  const hb = createHash('sha256').update(String(b)).digest();
  return timingSafeEqual(ha, hb);
}

// Poller-managed runtime state lives in connector.config. Preserve it for
// partial config patches, but let full connector saves from the JSON editor be
// authoritative so operators can reset cursors/dedup maps from the web UI.
const RUNTIME_CONFIG_KEYS = [
  'cursorTs',
  'cursor',
  'seenIds',
  'seenNumbers',
  'issueMap',
  'reviewPrIssueMap',
  'reviewPrHeads',
  'reviewPrTargets',
  'reviewPrRuleReceipts',
  'reviewPrReconciliation',
  'prCommentCursors',
  'prCommentErrors',
  'prActivityDiscovery',
  'prHealthSeededAt',
  'prHealthHeads',
  'tagMap',
  'githubIssueLinkBackfillSkipped',
];

// Credential fields in connector.config. They are replaced with SECRET_MASK in
// every API response so tokens never leave the process in plaintext, and a save
// that echoes the mask back is treated as "unchanged" (see preserveMaskedSecrets).
const SECRET_CONFIG_KEYS = ['token', 'bearerToken', 'authHeaderValue'];
const SECRET_MASK = '__stored__';
const GITHUB_ACTIVITY_CONFIG_KEYS = [
  'prActivityDiscovery',
  'prCommentCursors',
  'prCommentCursorTs',
  'seenPrCommentIds',
  'prCommentErrors',
];

function preserveMissingRuntimeConfig(prevConfig, nextConfig) {
  const prev = prevConfig || {};
  for (const key of RUNTIME_CONFIG_KEYS) {
    if (prev[key] !== undefined && nextConfig[key] === undefined) {
      nextConfig[key] = prev[key];
    }
  }
  return nextConfig;
}

// The UI round-trips the masked config on save, so a secret field still set to
// the mask means "unchanged" — restore the stored value instead of overwriting
// the real secret with the sentinel. An unknown mask (no prior value) is dropped.
function preserveMaskedSecrets(prevConfig, nextConfig) {
  const prev = prevConfig || {};
  for (const key of SECRET_CONFIG_KEYS) {
    if (nextConfig[key] !== SECRET_MASK) continue;
    if (prev[key] !== undefined) nextConfig[key] = prev[key];
    else delete nextConfig[key];
  }
  return nextConfig;
}

// Deep copy of state with every credential replaced by the mask, for responses.
function maskState(current) {
  const copy = cloneData(current);
  delete copy.artifactRequests;
  delete copy.artifactChannels;
  delete copy.artifactScopeEpochs;
  delete copy.artifactClosedChannels;
  // Incomplete operations can contain issue titles/descriptions. They are
  // internal recovery state, not automation settings, so never expose them.
  delete copy.githubIssueLinkOperations;
  delete copy.pullRequestLinkOperations;
  const legacy = copy.autopilotTriage?.legacy;
  if (legacy)
    copy.autopilotTriage.legacy = {
      importedAt: legacy.importedAt,
      executions: legacy.executions.length,
      workspaces: legacy.workspaces.length,
    };
  for (const connector of copy.connectors || []) {
    const config = connector.config;
    if (!config) continue;
    if (connector.type === 'github') {
      delete config.githubActivityAccountId;
      for (const cursor of Object.values(config.prCommentCursors || {})) {
        if (cursor) delete cursor.seenIds;
      }
      if (config.prActivityDiscovery) delete config.prActivityDiscovery.seen;
    }
    for (const key of SECRET_CONFIG_KEYS) {
      if (config[key]) config[key] = SECRET_MASK;
    }
  }
  return copy;
}

function sendState(res) {
  sendJson(res, 200, maskState(state));
}

async function upsertConnector(connector) {
  if (connector.type === 'github') {
    githubReviewRepositories(connector.config);
    githubReviewProjectMap(connector.config);
  }
  const previous = state.connectors.find((item) => item.id === connector.id);
  if (previous) {
    preserveMaskedSecrets(previous.config, connector.config);
    await preserveGithubActivityConfig(previous, connector);
    state.connectors[state.connectors.indexOf(previous)] = connector;
  } else {
    preserveMaskedSecrets(undefined, connector.config);
    if (connector.type === 'github') delete connector.config.githubActivityAccountId;
    state.connectors.push(connector);
  }
}

function upsertRule(input) {
  if (!input || typeof input !== 'object') throw new Error('invalid rule');
  const rule = {
    id: String(input.id || slug(input.name) || randomUUID()),
    name: String(input.name || input.id || 'Untitled rule'),
    enabled: Boolean(input.enabled),
    kind: input.kind ? String(input.kind) : 'script',
    config:
      input.config && typeof input.config === 'object'
        ? cloneData(input.config)
        : {},
    script: String(input.script || ''),
  };
  const index = state.rules.findIndex((item) => item.id === rule.id);
  if (index >= 0) state.rules[index] = rule;
  else state.rules.push(rule);
}

// PATCH must not let clients rewrite identity/type fields: `id` and `type` key
// the timers map and poll dispatch. Only mutable fields are accepted.
async function applyConnectorPatch(connector, patch) {
  if (!patch || typeof patch !== 'object') throw new Error('invalid patch');
  if ('config' in patch) {
    const next =
      patch.config && typeof patch.config === 'object' ? patch.config : {};
    const prev = connector.config;
    preserveMissingRuntimeConfig(prev, next);
    preserveMaskedSecrets(prev, next);
    if (connector.type === 'github') {
      githubReviewRepositories(next);
      githubReviewProjectMap(next);
    }
    await preserveGithubActivityConfig(connector, { ...connector, config: next });
    connector.config = next;
  }
  if ('name' in patch) connector.name = String(patch.name);
  if ('enabled' in patch) connector.enabled = Boolean(patch.enabled);
}

async function preserveGithubActivityConfig(previous, connector) {
  if (previous.type !== connector.type) githubLoginCache.delete(connector.id);
  if (connector.type !== 'github') return;
  const next = connector.config;
  delete next.githubActivityAccountId;
  if (previous.type !== 'github') return;
  const prev = previous.config;
  const resetDiscovery = next.prActivityDiscovery === null;
  const source = (config) => [
    githubApiBase(config),
    String(config.username || '').toLowerCase(),
  ];
  const nextSource = source(next);
  let sameSource = source(prev).every((value, index) => value === nextSource[index]);
  let accountId = sameSource ? prev.githubActivityAccountId : undefined;
  if (sameSource && prev.token !== next.token) {
    const hasActivity = prev.prActivityDiscovery || prev.prCommentCursorTs ||
      Object.keys(prev.prCommentCursors || {}).length || prev.seenPrCommentIds?.length;
    sameSource = false;
    accountId = undefined;
    if (hasActivity && next.token && (prev.token || prev.githubActivityAccountId)) {
      const account = await fetchGithubAccount(next);
      let previousAccountId = prev.githubActivityAccountId;
      if (!previousAccountId) {
        try {
          previousAccountId = (await fetchGithubAccount(prev)).id;
        } catch (error) {
          if (!resetDiscovery) {
            throw new Error('Cannot verify the previous GitHub account. Keep its token active during rotation or explicitly reset PR activity.', { cause: error });
          }
        }
      }
      sameSource = account.id === previousAccountId;
      accountId = account.id;
    }
  }
  if (!sameSource || prev.token !== next.token) {
    githubLoginCache.delete(connector.id);
  }
  // Settings forms can hold a snapshot from before the latest poll.
  for (const key of GITHUB_ACTIVITY_CONFIG_KEYS) {
    if (sameSource && prev[key] !== undefined) next[key] = prev[key];
    else delete next[key];
  }
  if (sameSource) startNewlyScopedGithubActivity(prev, next);
  const oldPrimary = `${prev.owner}/${prev.repo}`.toLowerCase();
  const newPrimary = `${next.owner}/${next.repo}`.toLowerCase();
  if (sameSource && oldPrimary !== newPrimary) {
    await moveGithubActivityRepository(next, oldPrimary, newPrimary);
  }
  if (sameSource && prev.reviewRepositories?.length && !next.reviewRepositories?.length &&
      next.prActivityDiscovery?.cursorTs) {
    const activity = next.prActivityDiscovery;
    const cursorTs = githubOldestScopedActivityCursor(prev);
    if (cursorTs && cursorTs < activity.cursorTs) {
      const overlapStart = new Date(Date.parse(cursorTs) - GITHUB_ACTIVITY_OVERLAP_MS).toISOString();
      next.prActivityDiscovery = {
        ...activity,
        cursorTs,
        startedAt: [activity.startedAt, overlapStart].filter(Boolean).sort()[0],
        complete: false,
      };
    }
  }
  if (accountId) next.githubActivityAccountId = accountId;
  if (resetDiscovery) {
    next.prActivityDiscovery = null;
    delete next.prCommentErrors;
  }
}

// A repository entering the explicit activity scope starts where collection
// stands, not at its history: from the automatic collection's last poll when
// switching from automatic, else now. Delivered IDs are kept.
function startNewlyScopedGithubActivity(prev, next) {
  const scope = (config) =>
    config.reviewRepositories?.length
      ? new Set([
          `${config.owner}/${config.repo}`.toLowerCase(),
          ...(config.reviewPrs ? githubReviewRepositories(config) : []),
        ])
      : new Set();
  const before = scope(prev);
  const added = [...scope(next)].filter((repository) => !before.has(repository));
  if (!added.length) return;
  const automatic =
    !before.size && normalizeOptionalTimestamp(next.prActivityDiscovery?.cursorTs);
  const start = automatic || new Date().toISOString();
  // Keep the automatic poll's overlap: its search can lag behind comments.
  const floor = automatic
    ? new Date(Date.parse(automatic) - GITHUB_ACTIVITY_OVERLAP_MS).toISOString()
    : start;
  const cursors = { ...next.prCommentCursors };
  for (const repository of added) {
    cursors[repository] = {
      cursorTs: start,
      startedAt: floor,
      seenIds: githubScopedActivityState(next, repository).seenIds || [],
    };
  }
  next.prCommentCursors = cursors;
}

async function moveGithubActivityRepository(config, oldPrimary, newPrimary) {
  const cursors = { ...config.prCommentCursors };
  const scoped = cursors[oldPrimary];
  const legacy = scoped || config.prCommentCursorTs || config.seenPrCommentIds?.length ? {
    ...scoped,
    cursorTs: scoped?.cursorTs || config.prCommentCursorTs,
    seenIds: [...new Set([...(scoped?.seenIds || []), ...(config.seenPrCommentIds || [])])],
  } : undefined;
  const activity = config.prActivityDiscovery;
  const pending = activity?.pendingPrs || [];
  delete config.prCommentCursorTs;
  delete config.seenPrCommentIds;
  if (legacy) cursors[oldPrimary] = legacy;
  if (legacy || pending.some((pr) => pr.repository === oldPrimary) ||
      config.reviewRepositories?.some((repository) => repository.trim().toLowerCase() === oldPrimary)) {
    const oldRepo = await fetchGithubRepository(config, oldPrimary);
    const newRepo = oldRepo && await fetchGithubRepository(config, newPrimary);
    if (oldRepo && newRepo && oldRepo.id === newRepo.id) {
      if (legacy) {
        const existing = cursors[newPrimary];
        const cursorTs = [legacy.cursorTs, existing?.cursorTs]
          .map((value) => normalizeOptionalTimestamp(value)).filter(Boolean).sort()[0];
        const startedAt = (!legacy.cursorTs || legacy.startedAt) &&
          (!existing?.cursorTs || existing.startedAt)
          ? [legacy.startedAt, existing?.startedAt]
            .map((value) => normalizeOptionalTimestamp(value)).filter(Boolean).sort()[0]
          : undefined;
        cursors[newPrimary] = { cursorTs, startedAt, seenIds: [...new Set([...(legacy.seenIds || []), ...(existing?.seenIds || [])])] };
        delete cursors[oldPrimary];
      }
      if (activity) {
        const moved = pending.map((pr) => pr.repository === oldPrimary ? {
          ...pr, repository: newPrimary, html_url: newRepo.html_url ? `${newRepo.html_url}/pull/${pr.number}` : pr.html_url,
        } : pr);
        config.prActivityDiscovery = { ...activity, pendingPrs: [...new Map(moved.map((pr) => [githubIssueLinkKey(pr), pr])).values()] };
      }
      if (config.reviewRepositories) {
        config.reviewRepositories = [...new Set(config.reviewRepositories.map((repository) =>
          repository.trim().toLowerCase() === oldPrimary ? newPrimary : repository
        ))];
      }
    }
  }
  config.prCommentCursors = cursors;
}

function applyRulePatch(rule, patch) {
  if (!patch || typeof patch !== 'object') throw new Error('invalid patch');
  if ('name' in patch) rule.name = String(patch.name);
  if ('enabled' in patch) rule.enabled = Boolean(patch.enabled);
  if ('kind' in patch) rule.kind = String(patch.kind);
  if ('config' in patch) {
    rule.config =
      patch.config && typeof patch.config === 'object'
        ? cloneData(patch.config)
        : {};
  }
  if ('script' in patch) rule.script = String(patch.script);
}

function normalizeConnector(input) {
  if (!input || typeof input !== 'object') throw new Error('invalid connector');
  const type = String(input.type || '');
  if (!type) throw new Error('connector type is required');
  return {
    id: String(input.id || `${type}-${randomUUID()}`),
    name: String(input.name || input.id || type),
    type,
    enabled: Boolean(input.enabled),
    config:
      input.config && typeof input.config === 'object' ? input.config : {},
  };
}

function findConnector(id) {
  const connector = state.connectors.find((item) => item.id === id);
  if (!connector) throw new Error(`connector not found: ${id}`);
  return connector;
}

function findRule(id) {
  const rule = state.rules.find((item) => item.id === id);
  if (!rule) throw new Error(`rule not found: ${id}`);
  return rule;
}

function scheduleAll() {
  githubCommentSyncCache.clear();
  for (const timer of timers.values()) clearInterval(timer);
  timers.clear();

  timers.set('retention', setInterval(() => {
    pruneAutomationState(state);
    persistState().catch((error) =>
      log('error', 'automation retention cleanup failed', { error: errorMessage(error) })
    );
  }, HOUR_MS));

  const routingTimer=setInterval(()=>reconcileNotificationRouting().catch(error=>log('warn','notification routing reconciliation failed',{error:errorMessage(error)})),20000);
  timers.set('notification-routing',routingTimer);
  reconcileNotificationRouting().catch(error=>log('warn','notification routing reconciliation failed',{error:errorMessage(error)}));
  // Master switch off: leave every automation poll timer cleared.
  if (state.enabled === false) return;

  timers.set('vibe-flow', setInterval(() => {
    reconcileVibeFlow().catch((error) =>
      log('error', 'vibe flow reconciliation failed', { error: errorMessage(error) })
    );
  }, 30000));

  const routineTimer = setInterval(() => {
    runDueRoutines().catch((error) =>
      log('error', 'routine scheduler failed', { error: errorMessage(error) })
    );
  }, 30000);
  timers.set('routines', routineTimer);
  runDueRoutines().catch((error) =>
    log('error', 'routine scheduler failed', { error: errorMessage(error) })
  );

  for (const connector of state.connectors) {
    if (!connector.enabled || !POLLABLE_TYPES.has(connector.type)) continue;
    // Guard against a non-numeric config value: Number("abc") is NaN, and
    // setInterval(fn, NaN) coerces the delay to 0, spinning the timer.
    const intervalSeconds = Number(
      connector.config?.intervalSeconds ?? connector.config?.pollSeconds
    );
    const safeSeconds = Number.isFinite(intervalSeconds)
      ? intervalSeconds
      : connector.type === 'vibe_events'
        ? 15
        : 60;
    const intervalMs = Math.max(safeSeconds, 10) * 1000;
    const timer = setInterval(() => {
      pollConnector(connector.id, false).catch((error) => {
        log('error', 'poll failed', {
          connectorId: connector.id,
          error: errorMessage(error),
        });
      });
    }, intervalMs);
    timers.set(connector.id, timer);
    pollConnector(connector.id, false).catch((error) => {
      log('error', 'initial poll failed', {
        connectorId: connector.id,
        error: errorMessage(error),
      });
    });
  }
}

async function runDueRoutines() {
  const now = new Date();
  for (const routine of state.routines || []) {
    if (!routine.enabled) continue;
    let occurrence;
    try { occurrence = scheduleOccurrence(routine, now); } catch (error) {
      await log('error', 'routine schedule invalid', { routineId: routine.id, error: errorMessage(error) });
      continue;
    }
    if (!occurrence || state.routineOccurrences[routine.id] === occurrence) continue;
    const event = { id: occurrence, type: 'schedule', source: 'schedule' };
    try {
      const matches = await routineConditionMatches(routine, event);
      if (!routine.enabled || !state.routines.includes(routine)) continue;
      if (!matches) {
        state.routineOccurrences[routine.id] = occurrence;
        await persistState();
        continue;
      }
    } catch (error) {
      await log('error', 'routine condition failed', {
        routineId: routine.id,
        error: errorMessage(error),
      });
      continue;
    }
    const result = await runRoutine(
      routine,
      event,
      `${routine.id}:${occurrence}`
    );
    if (result.status !== 'busy' && state.routines.includes(routine)) {
      state.routineOccurrences[routine.id] = occurrence;
      await persistState();
    }
  }
  await drainPendingRoutineEvents();
  await processRetryQueue();
}

async function dispatchRoutineEvent(event, onlyRoutine) {
  // Webhook events carry the execution id as `id`; journal events (`host:cursor`)
  // carry it as `executionId`.
  event = {
    ...(state.routineOrigins[event.id] || {}),
    ...(event.executionId ? state.routineOrigins[event.executionId] || {} : {}),
    ...event,
  };
  for (const routine of onlyRoutine ? [onlyRoutine] : state.routines || []) {
    if (!eventMatchesRoutine(routine,event)) {
      await notificationRouting.releasePending(routine,event);continue;
    }
    try {
      if (!(await routineConditionMatches(routine,event))) {
        await notificationRouting.releasePending(routine,event);continue;
      }
    } catch (error) {
      await log('error', 'routine condition failed', {
        routineId: routine.id,
        error: errorMessage(error),
      });
      continue;
    }
    if (event.notificationIntent === 'user_report') continue;
    if (event.autopilot && deliversToAutopilot(routine)) continue;
    if (deliversToAutopilot(routine)) {
      const triaged = await triageAutopilotEvent(routine, event);
      if (triaged === 'dropped') continue;
      if (triaged !== 'claimed' && !(await notificationRouting.claim(routine, event))) continue;
    }
    if (routine.coalesce && event.type !== 'vk_event_batch') {
      await routineCoalescer.add(routine, event);
      continue;
    }
    const key = routineEventKey(routine.id, event);
    const result = await runRoutine(routine, event, key);
    if (result.status === 'busy') await queueRoutineEvent(routine.id, event, key);
  }
}

// The routine's Autopilot host: the Vibe connector plus that host's bridge.
function autopilotTarget(routine) {
  const action = routine.action || {};
  const connector = findConnector(String(action.connectorId || 'vibe-default'));
  const bridge = connector.config?.hostBridges?.[action.targetHostId];
  return { connector, bridge, hostId: action.targetHostId };
}

// Facts for one triage candidate; a cloud completion resolves to its execution first.
async function triageFacts(connector, event, signal) {
  const item =
    event.kind === 'cloud.notification'
      ? await completionNotification(connector, event, signal)
      : event;
  const host = await triageHostResolver(connector)(item.hostId, signal);
  const facts = await host.get(
    `/api/automation-actions/triage-facts/${encodeURIComponent(item.executionId)}`,
    signal
  );
  if (
    facts?.hostId !== host.machineId ||
    (!facts.missing && facts.execution_id !== item.executionId)
  )
    throw new Error('triage facts mismatch');
  return facts;
}

// The owned-host catalog behind triage, shared for a minute per connector.
// A failed lookup drops the shared catalog, so one aborted request or a newly
// added host is retried on the next event instead of after a minute.
function triageHostResolver(connector) {
  const cached = triageResolverCache.get(connector.id);
  if (cached && Date.now() - cached.at < 60000) return cached.resolve;
  const shared = autopilotHostResolver(connector);
  const resolve = async (hostId, signal) => {
    try {
      return await shared(hostId, signal);
    } catch (error) {
      if (triageResolverCache.get(connector.id)?.resolve === resolve)
        triageResolverCache.delete(connector.id);
      throw error;
    }
  };
  triageResolverCache.set(connector.id, { at: Date.now(), resolve });
  return resolve;
}

// Every Autopilot session on the bridged hosts. One unreadable host fails the
// set: a missing session would make the Autopilot's own work look like the
// user's. A failure is remembered for 30 seconds so a hung host costs one
// timeout, not one per event.
async function autopilotSessionSet(connector, signal, fresh = false) {
  const cached = autopilotSessionCache.get(connector.id);
  if (cached) {
    const age = Date.now() - cached.at;
    if (cached.error && age < 30000) throw cached.error;
    // A fresh read is for a just-created Autopilot session; ten seconds of
    // reuse keeps other agents' sessions from refetching on every event.
    if (cached.sessions && age < (fresh ? 10000 : 60000)) return cached.sessions;
  }
  try {
    const bridges = Object.entries(connector.config?.hostBridges || {}).filter(
      ([, bridge]) => bridge?.baseUrl
    );
    if (!bridges.length) throw new Error('no host bridges');
    const sessions = new Set();
    for (const [machineId, bridge] of bridges) {
      const page = await vibeApi(
        connector,
        'GET',
        '/api/automation-actions/autopilot-sessions',
        undefined,
        bridge.baseUrl,
        undefined,
        signal
      );
      if (page?.hostId !== machineId || !Array.isArray(page.sessions))
        throw new Error('autopilot sessions mismatch');
      for (const id of page.sessions) if (typeof id === 'string' && id) sessions.add(id);
    }
    autopilotSessionCache.set(connector.id, { at: Date.now(), sessions });
    return sessions;
  } catch (error) {
    autopilotSessionCache.set(connector.id, { at: Date.now(), error });
    throw error;
  }
}

function recordTriage(id, entry) {
  autopilotTriageJournal[id] = entry;
  autopilotTriageJournal = pruneJournal(autopilotTriageJournal, Date.now());
  void enqueueWrite(AUTOPILOT_TRIAGE_PATH, () => JSON.stringify(autopilotTriageJournal));
}

// Runs before an event joins an Autopilot batch. Returns 'dropped' when triage
// handled it, 'claimed' when it already holds the alert's claim, else null.
// Any failure here keeps the event on the normal path.
async function triageAutopilotEvent(routine, event) {
  if (AUTOPILOT_TRIAGE === 'off' || !isCandidate(event)) return null;
  const alert = event.kind === 'cloud.notification';
  let claimed = false;
  try {
    const connector = findConnector(String(routine.action.connectorId || 'vibe-default'));
    const signal = AbortSignal.timeout(3000);
    const triage = createTriage({
      facts: (item) => triageFacts(connector, item, signal),
      sessions: ({ fresh } = {}) => autopilotSessionSet(connector, signal, fresh),
      legacy: () => state.autopilotTriage?.legacy,
      record: recordTriage,
    });
    if (AUTOPILOT_TRIAGE === 'shadow') {
      void triage(event).catch(() => {});
      return null;
    }
    // Hold the alert first, so a slow decision cannot let it fall back to the user.
    if (alert) {
      if (!(await notificationRouting.claim(routine, event))) return 'dropped';
      claimed = true;
    }
    const verdict = await triage(event);
    if (
      verdict.decision !== 'drop' ||
      verdict.holdout ||
      !state.autopilotTriage?.enabledRules?.includes(verdict.rule)
    )
      return claimed ? 'claimed' : null;
    recordTriage(event.id, { ...verdict, applied: true });
    if (!alert) return 'dropped';
    const outcome = await notificationRouting.disposeByRule(routine, event, {
      rule: verdict.rule,
      version: TRIAGE_VERSION,
      execution_id: verdict.executionId,
      workspace_id: verdict.workspaceId,
      source_machine_id: verdict.sourceMachineId,
    });
    if (outcome === 'not_frozen') {
      // The claim holds no token to hand off: the normal path delivers it.
      recordTriage(event.id, { ...verdict, applied: false, disposal: outcome });
      return 'claimed';
    }
    return 'dropped';
  } catch (error) {
    await log('warn', 'autopilot triage fell back to delivery', {
      routineId: routine.id,
      error: errorMessage(error),
    });
    return claimed ? 'claimed' : null;
  }
}

// Is the routine's host running an Autopilot? Cached a minute per host; the
// delivery path refreshes it with what it actually found.
async function autopilotActive(routine) {
  const { connector, bridge, hostId } = autopilotTarget(routine);
  if (!connector.enabled || !bridge?.baseUrl) return false;
  const cached = autopilotPresence.get(hostId);
  if (cached && Date.now() - cached.checkedAt < 60000) return cached.active;
  const autopilot = await vibeApi(
    connector,
    'GET',
    '/api/workspaces/autopilot',
    undefined,
    bridge.baseUrl
  ).catch((error) => {
    if (error?.status === 404) return null;
    // An unreachable host is asked again in a minute, not on every event:
    // this runs inside the event loop.
    autopilotPresence.set(hostId, { active: false, checkedAt: Date.now() });
    throw error;
  });
  const active = Boolean(autopilot?.data?.session?.id);
  autopilotPresence.set(hostId, { active, checkedAt: Date.now() });
  return active;
}

async function releaseClaimedNotifications(routine,event) {
  await notificationRouting.release(routine,event);
}

// Events buffered when the worker stopped (quiet window, interval or hourly
// hold) re-enter the coalescer with their timers re-armed.
function restoreRoutineBuffers() {
  for (const [routineId, snapshot] of Object.entries(state.routineBuffers)) {
    const routine = state.routines.find((item) => item.id === routineId);
    if (routine?.coalesce) routineCoalescer.restore(routine, snapshot);
    else delete state.routineBuffers[routineId];
  }
}

// A coalesced batch runs through the normal routine path, keyed by the batch id
// (first..last event), so busy targets queue it like any other event.
async function flushCoalescedRoutine(routineId, batch) {
  const routine = state.routines.find((item) => item.id === routineId);
  if (!routine?.enabled) {
    // Turned off while coalescing: what it claimed goes back to the inbox.
    if (routine) await releaseClaimedNotifications(routine, batch);
    return;
  }
  const key = routineEventKey(routine.id, batch);
  const result = await runRoutine(routine, batch, key);
  if (result.status === 'busy') await queueRoutineEvent(routine.id, batch, key);
}

// A retry that ran out goes through the same door as a journal event so the
// Autopilot routine hears it. Its own failure never re-announces itself.
async function announceRetryExhausted(details) {
  const event = retryExhaustedEvent(details);
  const key = automationEventKey(event);
  if (state.eventReceipts[key]) return;
  try {
    await processAutomationEvent(key, event);
  } catch (error) {
    await log('warn', 'retry exhaustion not delivered to routines', {
      retryId: details.retryId,
      error: errorMessage(error),
    });
  }
}

// Unlike an exhausted retry, a delivery that throws leaves the PR "left" so
// the next review poll announces it again; routine run failures themselves go
// to the routine retry queue.
async function announceReviewRequested(connector, pr) {
  const event = reviewRequestedEvent({
    connectorId: connector.id,
    repository: pr.repository,
    number: pr.number,
    url: pr.html_url,
    headSha: pr.headSha,
    previousHeadSha: pr.previousHeadSha,
    issueId: pr.issueId,
    awaitingEndedAt: pr.awaitingEndedAt,
  });
  const key = automationEventKey(event);
  // A crash mid-delivery leaves `indeterminate`: redeliver (a repeat wake is
  // harmless, a lost one skips the round).
  if (state.eventReceipts[key]?.status === 'succeeded') return;
  await processAutomationEvent(key, event);
}

async function processAutomationEvent(key, event) {
  state.eventReceipts[key] = { status: 'running', receivedAt: Date.now() };
  await persistState();
  try {
    await runRules(event);
    await dispatchRoutineEvent(event);
    state.eventReceipts[key].status = 'succeeded';
    await persistState();
  } catch (error) {
    delete state.eventReceipts[key];
    await persistState();
    throw error;
  }
}

async function routineConditionMatches(routine, event) {
  const ruleId = routine.condition?.ruleId;
  if (!ruleId) return true;
  const rule = state.rules.find((item) => item.id === ruleId);
  if (!rule?.enabled || rule.kind !== 'condition')
    throw new Error(`enabled condition rule not found: ${ruleId}`);
  const result = Boolean(await runRule(rule, event, true, routine.action));
  return routine.condition.expected === undefined
    ? result
    : result === Boolean(routine.condition.expected);
}

async function queueRoutineEvent(routineId, event, idempotencyKey) {
  if (
    state.routineIdempotency[idempotencyKey] ||
    state.pendingRoutineEvents.some((item) => item.idempotencyKey === idempotencyKey)
  ) return;
  state.pendingRoutineEvents.push({ routineId, event: redactEvent(event), idempotencyKey });
  await persistState();
}

async function drainPendingRoutineEvents() {
  for (const item of [...state.pendingRoutineEvents]) {
    const routine = state.routines.find((entry) => entry.id === item.routineId);
    if (!routine || !routine.enabled) continue;
    const result = await runRoutine(routine, item.event, item.idempotencyKey);
    if (result.status === 'busy') continue;
    state.pendingRoutineEvents = state.pendingRoutineEvents.filter(
      (entry) => entry.idempotencyKey !== item.idempotencyKey
    );
    await persistState();
  }
}

async function runRoutine(routine, event, idempotencyKey) {
  // A condition read can outlive deletion, disabling, or replacement of its routine.
  if (
    !state.routines.includes(routine) ||
    (!routine.enabled && event.source !== 'manual')
  )
    return { ok: false, status: 'skipped' };
  if (routineInFlight.has(routine.id)) return { ok: false, status: 'busy' };
  const targetHostId = routine.action?.targetHostId;
  if (targetHostId && routineHostInFlight.has(targetHostId))
    return { ok: false, status: 'busy' };
  if (state.routineIdempotency[idempotencyKey])
    return { ok: true, status: 'succeeded' };
  // Retry records fence redelivery even after their terminal claim expires.
  const retry = state.retryQueue.find(
    (item) => item.event?.routineIdempotencyKey === idempotencyKey
  );
  if (retry)
    return {
      ok: false,
      status: retry.status === 'exhausted' ? 'exhausted' : 'retrying',
    };
  const existingClaim = state.routineClaims[idempotencyKey];
  if (existingClaim)
    return {
      ok: existingClaim.status === 'succeeded',
      status: existingClaim.status,
    };
  const run = {
    id: randomUUID(),
    routineId: routine.id,
    idempotencyKey,
    status: 'running',
    trigger: routineRunTrigger(event),
    targetHostId: routine.action?.targetHostId || null,
    startedAt: new Date().toISOString(),
    attempts: 1,
    maxAttempts: RETRY_MAX_ATTEMPTS,
    error: null,
  };
  state.routineRuns.unshift(run);
  state.routineRuns = state.routineRuns.slice(0, MAX_LOGS);
  state.routineClaims[idempotencyKey] = {
    runId: run.id,
    routineId: routine.id,
    status: 'running',
    updatedAt: Date.now(),
  };
  routineInFlight.add(routine.id);
  if (targetHostId) routineHostInFlight.add(targetHostId);
  try {
    await persistState(event.source === 'artifact');
    const result = await executeRoutineAction(routine, {
      ...event,
      routineIdempotencyKey: idempotencyKey,
    });
    completeRoutineRun(routine, idempotencyKey, run, result);
  } catch (error) {
    run.status = event.source === 'artifact' ? 'exhausted' : 'retrying';
    state.routineClaims[idempotencyKey].status = run.status;
    state.routineClaims[idempotencyKey].updatedAt = Date.now();
    run.error = errorMessage(error);
    if (event.source !== 'artifact')
      await enqueueRoutineRetry(routine, event, idempotencyKey, error);
    else if (event.kind !== 'automation.retry_exhausted')
      await announceRetryExhausted({
        what: 'routine_run',
        retryId: `run:${run.id}`,
        routineId: routine.id,
        attempts: 1,
        error: run.error,
      });
  } finally {
    run.finishedAt = new Date().toISOString();
    routineInFlight.delete(routine.id);
    if (targetHostId) routineHostInFlight.delete(targetHostId);
    await persistState();
  }
  return { ok: run.status === 'succeeded', run };
}

function removeRoutine(id) {
  state.routines = state.routines.filter((item) => item.id !== id);
  state.pendingRoutineEvents = state.pendingRoutineEvents.filter(
    (item) => item.routineId !== id
  );
  state.retryQueue = state.retryQueue.filter(
    (item) => item.ruleId !== `routine:${id}`
  );
  delete state.routineOccurrences[id];
  delete state.routineBuffers[id];
  delete state.routineQueuedPrompts[id];
}

function completeRoutineRun(routine, key, run, result) {
  const claim = (state.routineClaims[key] ||= {
    runId: run?.id || randomUUID(),
  });
  Object.assign(claim, {
    routineId: routine.id,
    status: 'succeeded',
    updatedAt: Date.now(),
  });
  state.routineIdempotency[key] = claim.runId;
  if (run) {
    run.status = 'succeeded';
    run.error = null;
    if (result?.skipped) run.skipped = result.skipped;
  }
  if (
    routine.trigger?.type === 'schedule' &&
    routine.trigger.at &&
    !result?.skipped &&
    state.routines.includes(routine)
  )
    removeRoutine(routine.id);
}

async function restoreInterruptedRoutineRuns() {
  for (const run of state.routineRuns) {
    if (run.status !== 'retrying' || !run.idempotencyKey) continue;
    const hasRetry = state.retryQueue.some(
      (item) => item.event?.routineIdempotencyKey === run.idempotencyKey
    );
    if (!hasRetry)
      await queueRoutineEvent(run.routineId, run.trigger, run.idempotencyKey);
  }
}

const reconciliationInFlight = new Set();
async function reconcileRoutineAutopilot(input) {
  const connector = findConnector(input.connectorId);
  const github = findConnector(input.githubConnectorId);
  if (
    !connector.enabled ||
    connector.type !== 'vibe_kanban' ||
    !github.enabled ||
    github.type !== 'github'
  )
    throw new Error('enabled, scoped reconciliation connectors required');
  const repositories = githubReviewRepositories(github.config);
  if (!repositories.length) throw new Error('repository allowlist required');
  validateReconciliationScope(input, repositories);
  const projects = new Map();
  for (const project of reconciliationProjects(input)) {
    const projectConnector = findConnector(
      project.connectorId || input.connectorId
    );
    if (
      !projectConnector.enabled ||
      projectConnector.type !== 'vibe_kanban' ||
      projectConnector.config.projectId !== project.projectId
    )
      throw new Error(
        'enabled, scoped reconciliation connector required for each project'
      );
    projects.set(project.projectId, projectConnector);
  }
  const signal = AbortSignal.timeout(90000);
  const catalog = await vibeApi(
    connector,
    'GET',
    '/v1/hosts',
    undefined,
    undefined,
    undefined,
    signal
  );
  for (const machineId of input.hosts) {
    if (
      !catalog.hosts?.some(
        (host) => host.machine_id === machineId && host.access_role === 'owner'
      ) ||
      !connector.config.hostBridges?.[machineId]?.baseUrl
    )
      throw new Error('owned configured host required');
  }
  const projectScope = reconciliationProjects(input)
    .map(({ projectId, reviewTagId }) => [
      projectId,
      reviewTagId,
      projects.get(projectId).id,
    ])
    .sort();
  const hostScope = [...new Set(input.hosts)].sort();
  const scopeKey = (...scope) =>
    createHash('sha256').update(JSON.stringify(scope)).digest('hex');
  const primary = projectScope.find(([, , id]) => id === connector.id);
  const legacyKey = primary
    ? scopeKey(connector.id, github.id, primary[0], primary[1], hostScope)
    : undefined;
  const key =
    (projectScope.length === 1 && legacyKey) ||
    scopeKey(connector.id, github.id, projectScope, hostScope);
  if (reconciliationInFlight.has(key))
    throw new Error('reconciliation already running');
  reconciliationInFlight.add(key);
  try {
    const verifyingAudit = input.verifyAuditFingerprint !== undefined;
    const records = verifyingAudit
      ? state.autopilotReconciliations ?? {}
      : (state.autopilotReconciliations ||= {});
    if (verifyingAudit && records[key]?.pending?.fingerprint !== input.verifyAuditFingerprint)
      return { status: 'stale' };
    const legacy = legacyKey && records[legacyKey];
    // Scope expansion needs a fresh baseline but must retain unresolved board work.
    const record = (records[key] ||= legacy
      ? { boardReviews: legacy.boardReviews, boardPending: legacy.boardPending }
      : {});
    // `/rate_limit` itself is free; an unreadable budget leaves the per-response check.
    const budget = await fetch(`${githubApiBase(github.config)}/rate_limit`, {
      headers: githubHeaders(github.config.token),
      signal: AbortSignal.any([signal, AbortSignal.timeout(15000)]),
    })
      .then((response) => (response.ok ? response.json() : null))
      .catch(() => null);
    checkGithubBudget(
      budget?.resources?.core?.remaining,
      AUTOPILOT_GITHUB_RESERVE,
      budget?.resources?.core?.reset
    );
    const login = await githubLogin(
      github,
      AbortSignal.any([signal, AbortSignal.timeout(15000)])
    );
    const collect = (terminalReviews) =>
      collectReconciliation({
        scope: input,
        repositories,
        terminalReviews,
        signal,
        boardData: (noteId) => {
          const channels = Object.values(state.artifactChannels || {}).filter(
            (channel) =>
              channel?.scope?.kind === 'drawer' &&
              String(channel.scope.note_id).toLowerCase() ===
                noteId.toLowerCase() &&
              Array.isArray(channel.data?.rows)
          );
          return channels.length === 1 ? channels[0].data.rows : undefined;
        },
        github: async (path) => {
          const response = await fetch(
            `${githubApiBase(github.config)}${path}`,
            {
              headers: githubHeaders(github.config.token),
              signal: AbortSignal.any([signal, AbortSignal.timeout(15000)]),
            }
          );
          const remaining = response.headers.get('x-ratelimit-remaining');
          if (remaining !== null)
            checkGithubBudget(
              Number(remaining),
              AUTOPILOT_GITHUB_RESERVE,
              Number(response.headers.get('x-ratelimit-reset'))
            );
          if (!response.ok) throw new Error('GitHub reconciliation failed');
          return response.json();
        },
        graphql: (query) =>
          githubGraphql(github, query, {}, {
            signal: AbortSignal.any([signal, AbortSignal.timeout(15000)]),
            budgetReserve: AUTOPILOT_GITHUB_RESERVE,
          }),
        discover: async (repository) =>
          githubSearchPrs(
            github,
            repository,
            `is:open review-requested:${login}`,
            login,
            { signal }
          ),
        vibe: (method, path, body, project) =>
          vibeApi(
            project ? projects.get(project.projectId) : connector,
            method,
            path,
            body,
            undefined,
            undefined,
            signal
          ),
        host: (machineId) =>
          vibeApi(
            connector,
            'GET',
            '/api/automation-actions/autopilot-snapshot',
            undefined,
            connector.config.hostBridges[machineId].baseUrl,
            undefined,
            signal
          ),
      });
    const report = await reconcileAutopilot({
      scope: input,
      collect,
      acknowledgedAt: input.acknowledgedAt,
      record,
      persist: () => persistState(true),
    });
    if (report.counts)
      log('info', verifyingAudit ? 'autopilot audit verification GitHub reads' : 'autopilot reconciliation GitHub reads', {
        prs: report.counts.prs,
        unresolvedDispatches: report.unresolvedDispatchCount,
        ...report.githubReads,
      });
    if (report.changed && report.changes) {
      const counts = {};
      for (const { kind } of report.changes.checks)
        counts[kind] = (counts[kind] ?? 0) + 1;
      log('info', 'autopilot reconciliation changes', {
        counts,
        scopeChanged: report.changes.scopeChanged,
        unscopedRegistryChange: report.changes.registryChanged,
        boardPending: report.boardPending.length,
      });
    }
    return report;
  } finally {
    reconciliationInFlight.delete(key);
  }
}

async function completionNotification(connector, item, signal) {
  const response = await vibeApi(
    connector,
    'GET',
    `/v1/notifications/${encodeURIComponent(item.notificationId)}`,
    undefined,
    undefined,
    undefined,
    signal
  );
  const notification = response.data || response;
  const match = /^execution:([0-9a-f-]{36}):Completed$/i.exec(
    notification.source_key || ''
  );
  if (
    notification.id !== item.notificationId ||
    notification.revision !== item.notificationRevision ||
    notification.intent !== 'raw_event' ||
    !match ||
    !notification.payload?.host_id ||
    !notification.payload?.workspace_id
  )
    throw new Error('notification is not a bound completion');
  return {
    ...item,
    hostId: notification.payload.host_id,
    workspaceId: notification.payload.workspace_id,
    executionId: match[1],
  };
}

function autopilotHostResolver(connector) {
  let catalog;
  return async (hostId, signal) => {
    catalog ||= vibeApi(
      connector,
      'GET',
      '/v1/hosts',
      undefined,
      undefined,
      undefined,
      signal
    );
    const host = (await catalog).hosts?.find(
      (item) => item.id === hostId && item.access_role === 'owner'
    );
    const bridge = connector.config?.hostBridges?.[host?.machine_id];
    if (!bridge?.baseUrl) throw new Error('unconfigured owned host');
    return {
      machineId: host.machine_id,
      get: (path, signal) =>
        vibeApi(
          connector,
          'GET',
          path,
          undefined,
          bridge.baseUrl,
          undefined,
          signal
        ),
    };
  };
}

async function executeRoutineAction(routine, event) {
  const action = routine.action || {};
  const connector = findConnector(String(action.connectorId || 'vibe-default'));
  if (!connector.enabled || connector.type !== 'vibe_kanban')
    throw new Error('enabled Vibe connector is required');
  const input = cloneData(action.input || {});
  const bridge = action.targetHostId
    ? connector.config?.hostBridges?.[action.targetHostId]
    : null;
  if (action.targetHostId && !bridge?.baseUrl)
    throw new Error(
      `target host offline or unconfigured: ${action.targetHostId}`
    );
  if (bridge) validateRoutineScope(bridge, input);
  let host;
  if (bridge) {
    host = await vibeApi(
      connector,
      'GET',
      '/api/automation-actions/status',
      undefined,
      bridge.baseUrl
    );
    if (host?.hostId !== action.targetHostId)
      throw new Error(`target host identity mismatch: ${action.targetHostId}`);
    if (action.type === 'start_workspace' && host.busy)
      throw new Error(`target host busy: ${action.targetHostId}`);
  }
  const meta = {
    originRoutineId: routine.id,
    routineChain: [...(event.routineChain || []), routine.id],
    idempotencyKey: event.routineIdempotencyKey,
  };
  if (action.type === 'run_rule') {
    const rule = state.rules.find(
      (item) =>
        item.id === input.ruleId &&
        item.enabled &&
        (!item.kind || item.kind === 'script')
    );
    if (!rule) throw new Error('enabled registered script Rule required');
    return runRule(rule, {
      ...event,
      ...meta,
      source: 'routine',
      type: 'rule',
      targetHostId: action.targetHostId,
      connectorId: connector.id,
    });
  }
  if (action.type === 'create_issue') {
    const result = await createVibeIssue(
      connector.id,
      input,
      { ...event, ...meta },
      { id: routine.id }
    );
    await rememberRoutineOrigin(result?.data?.id, meta);
    return result;
  }
  if (action.type === 'start_workspace') {
    const { max_execution_seconds: maxExecutionSeconds, ...payload } = input;
    const result = await vibeApi(
      connector,
      'POST',
      '/api/workspaces/start',
      payload,
      bridge.baseUrl,
      meta
    );
    await scheduleRoutineStop(
      connector,
      bridge.baseUrl,
      result,
      maxExecutionSeconds
    );
    await Promise.all([
      rememberRoutineOrigin(result?.data?.workspace?.id, meta),
      rememberRoutineOrigin(result?.data?.execution_process?.id, meta),
    ]);
    return result;
  }
  if (action.type === 'send_prompt') {
    const {
      sessionId: explicitSessionId,
      target,
      scope: _scope,
      queue: queueRequested,
      prompt,
      ...payload
    } = input;
    let sessionId = explicitSessionId;
    let executorConfig = payload.executor_config;
    if (!sessionId) {
      if (target !== 'autopilot')
        throw new Error('sessionId or target "autopilot" is required');
      const autopilot = await vibeApi(
        connector,
        'GET',
        '/api/workspaces/autopilot',
        undefined,
        bridge.baseUrl
      ).catch((error) => {
        if (error?.status === 404) return null;
        throw error;
      });
      autopilotPresence.set(action.targetHostId, {
        active: Boolean(autopilot?.data?.session?.id),
        checkedAt: Date.now(),
      });
      if (!autopilot?.data?.session?.id) {
        if (
          (event.events || [event]).some(
            (item) => item.kind === 'drawer.comment'
          )
        )
          throw new Error(
            'Drawer comment delivery waits for an active autopilot'
          );
        await log('info', 'send_prompt skipped: no active autopilot', {
          routineId: routine.id,
          targetHostId: action.targetHostId,
        });
        await releaseClaimedNotifications(routine, event);
        return { skipped: 'no active autopilot' };
      }
      sessionId = autopilot.data.session.id;
      executorConfig ||= autopilot.data.executor_config;
    }
    const autopilotPolicy = Boolean(
      !explicitSessionId && !payload.executor_config && host?.autopilotQueuedPolicy
    );
    if (!executorConfig?.executor && !autopilotPolicy)
      throw new Error('autopilot executor config is unavailable; set input.executor_config');
    // A managed automatic send never steals the current turn, even for a
    // routine which previously used a direct follow-up when idle.
    const queue = queueRequested || autopilotPolicy;
    const canSend = () =>
      state.routines.includes(routine) &&
      ((state.enabled !== false && routine.enabled) || event.source === 'manual');
    const queued = state.routineQueuedPrompts[routine.id];
    if (
      queue &&
      queued?.sessionId === sessionId &&
      queued.targetHostId === action.targetHostId
    ) {
      let receipt;
      if (
        queued.idempotencyKey &&
        (!queued.messageId || queued.idempotencyKey === meta.idempotencyKey)
      ) {
        receipt = await vibeApi(
          connector,
          'GET',
          `/api/automation-actions/receipts/${encodeURIComponent(queued.idempotencyKey)}`,
          undefined,
          bridge.baseUrl
        );
        if (!['missing', 'succeeded'].includes(receipt.status))
          throw new Error(
            'previous queued prompt has an indeterminate action outcome'
          );
        if (
          receipt.status === 'succeeded' &&
          queued.idempotencyKey === meta.idempotencyKey
        )
          return receipt.response;
        const accepted = receipt.response?.data?.messages?.findLast(
          (item) =>
            createHash('sha256').update(item.data.message).digest('hex') ===
            queued.promptHash
        );
        if (accepted) queued.messageId = accepted.id;
      }
      const pending = await vibeApi(
        connector,
        'GET',
        `/api/sessions/${encodeURIComponent(sessionId)}/queue`,
        undefined,
        bridge.baseUrl
      );
      if (!['empty', 'queued'].includes(pending?.data?.status))
        throw new Error('session queue status is unavailable');
      if (
        !queued.messageId &&
        receipt?.status === 'succeeded' &&
        receipt.action === 'notification_handoff'
      ) {
        queued.messageId = pending.data.messages?.findLast(
          (item) =>
            createHash('sha256').update(item.data.message).digest('hex') ===
            queued.promptHash
        )?.id;
      }
      if (
        pending.data.messages?.some(
          (message) => message.id === queued.messageId
        ) &&
        // A queued check cannot stand in for a different user's comment.
        !(event.events || [event]).some(
          (item) => item.kind === 'drawer.comment'
        )
      ) {
        await releaseClaimedNotifications(routine, event);
        await log(
          'info',
          'send_prompt skipped: previous routine prompt is still queued',
          {
            routineId: routine.id,
            sessionId,
            messageId: queued.messageId,
          }
        );
        return { skipped: 'previous routine prompt is still queued' };
      }
    }
    let queuedPrompt;
    const build = async (event) => {
      const message = renderPromptTemplate(prompt, event);
      queuedPrompt = message;
      if (queue) {
        // The router has removed expired alerts before rendering this exact delivery.
        state.routineQueuedPrompts[routine.id] = {
          sessionId,
          targetHostId: action.targetHostId,
          idempotencyKey: meta.idempotencyKey,
          promptHash: createHash('sha256').update(message).digest('hex'),
        };
        // Claimed notifications already have durable intent in the central handoff protocol.
        const claimed =
          !explicitSessionId &&
          (event.events || [event]).some((item) => item.notificationClaim);
        await persistState(!claimed);
      }
      return {
        path: `/api/sessions/${encodeURIComponent(sessionId)}/${queue ? 'queue' : 'follow-up'}`,
        payload: queue
          ? {
              message,
              ...(autopilotPolicy
                ? { autopilot_policy: true }
                : { executor_config: executorConfig }),
            }
          : { ...payload, prompt: message, executor_config: executorConfig },
        meta,
      };
    };
    const delivery = explicitSessionId && (await build(event));
    const result = !explicitSessionId
      ? await notificationRouting.deliver(routine, event, build, canSend)
      : await vibeApi(
          connector,
          'POST',
          delivery.path,
          delivery.payload,
          bridge.baseUrl,
          meta
        );
    if (result?.skipped) {
      if (result.skipped === 'dispatch cancelled' &&
          state.routineQueuedPrompts[routine.id]?.idempotencyKey === meta.idempotencyKey)
        delete state.routineQueuedPrompts[routine.id];
      await log('info', `send_prompt skipped: ${result.skipped}`, {
        routineId: routine.id,
      });
    }
    if (queue && !result?.skipped) {
      const receipt =
        !result?.data &&
        (await vibeApi(
          connector,
          'GET',
          `/api/automation-actions/receipts/${encodeURIComponent(meta.idempotencyKey)}`,
          undefined,
          bridge.baseUrl
        ));
      const pending =
        result?.data ||
        receipt?.response?.data ||
        (
          await vibeApi(
            connector,
            'GET',
            `/api/sessions/${encodeURIComponent(sessionId)}/queue`,
            undefined,
            bridge.baseUrl
          )
        )?.data;
      if (!['empty', 'queued'].includes(pending?.status))
        throw new Error('session queue status is unavailable after delivery');
      const message = pending.messages?.findLast(
        (item) => item.data?.message === queuedPrompt
      );
      if (message)
        state.routineQueuedPrompts[routine.id] = {
          sessionId,
          targetHostId: action.targetHostId,
          messageId: message.id,
        };
      else delete state.routineQueuedPrompts[routine.id];
    }
    await rememberRoutineOrigin(result?.data?.id, meta);
    return result;
  }
  if (action.type === 'notification')
    return vibeApi(
      connector,
      'POST',
      '/api/automation-actions/notification',
      input,
      bridge.baseUrl,
      meta
    );
  throw new Error(`unsupported routine action: ${action.type}`);
}

async function rememberRoutineOrigin(id, meta) {
  if (!id) return;
  state.routineOrigins[String(id)] = meta;
  const keys = Object.keys(state.routineOrigins);
  for (const stale of keys.slice(0, Math.max(0, keys.length - MAX_LOGS)))
    delete state.routineOrigins[stale];
  await persistState();
}

async function scheduleRoutineStop(connector, baseUrl, result, seconds) {
  const workspaceId = result?.data?.workspace?.id;
  if (!workspaceId || !seconds) return;
  const deadline = {
    workspaceId,
    connectorId: connector.id,
    baseUrl,
    stopAt: Date.now() + seconds * 1000,
  };
  state.routineDeadlines = state.routineDeadlines.filter(
    (item) => item.workspaceId !== workspaceId
  );
  state.routineDeadlines.push(deadline);
  await persistState();
  armRoutineDeadline(deadline);
}

function restoreRoutineDeadlines() {
  for (const deadline of state.routineDeadlines) armRoutineDeadline(deadline);
}

function armRoutineDeadline(deadline) {
  const delay = Math.max(0, deadline.stopAt - Date.now());
  const timer = setTimeout(async () => {
    const connector = state.connectors.find((item) => item.id === deadline.connectorId);
    try {
      if (!connector) throw new Error(`connector not found: ${deadline.connectorId}`);
      await vibeApi(
      connector,
      'POST',
      `/api/workspaces/${encodeURIComponent(deadline.workspaceId)}/execution/stop`,
      undefined,
      deadline.baseUrl
      );
      state.routineDeadlines = state.routineDeadlines.filter(
        (item) => item.workspaceId !== deadline.workspaceId
      );
      await persistState();
    } catch (error) {
      await log('error', 'routine execution timeout stop failed', {
        workspaceId: deadline.workspaceId,
        error: errorMessage(error),
      });
      deadline.stopAt = Date.now() + retryDelay(1);
      await persistState();
      armRoutineDeadline(deadline);
    }
  }, delay);
  if (typeof timer.unref === 'function') timer.unref();
}

async function enqueueRoutineRetry(routine, event, idempotencyKey, error) {
  const syntheticRule = { id: `routine:${routine.id}` };
  await enqueueRetry(syntheticRule, { ...redactEvent(event), routineId: routine.id, routineIdempotencyKey: idempotencyKey }, error);
}

async function saveConnectorAfterPoll(id, change) {
  const queued = connectorSaves.get(id);
  if (!queued && !state.connectors.some((connector) => connector.id === id && connector.type === 'github')) {
    await change();
    return persistState();
  }
  // Keep the connector configuration stable until the poll has saved its receipt.
  const previous = queued || pollInFlight.get(id);
  const save = Promise.resolve(previous).catch(() => {}).then(async () => {
    await change();
    await persistState();
  }).finally(() => {
    if (connectorSaves.get(id) === save) connectorSaves.delete(id);
  });
  connectorSaves.set(id, save);
  return save;
}

function pollConnector(id, manual) {
  const saving = connectorSaves.get(id);
  if (saving) {
    return manual
      ? saving.then(() => pollConnector(id, true))
      : Promise.resolve({ ok: true, skipped: 'in-flight' });
  }
  const existing = pollInFlight.get(id);
  if (existing) {
    // Interval ticks skip a busy connector; a manual poll awaits the live run
    // so the API still returns a real result rather than a duplicate run.
    if (!manual) return Promise.resolve({ ok: true, skipped: 'in-flight' });
    // A joined interval GitHub run leaves no issue sync to wait for
    // (issueSync null); a manual poll always syncs, so poll again after it.
    return existing.then((result) =>
      result?.issueSync === null
        ? pollConnector(id, true)
        : withIssueSyncResult(result)
    );
  }
  const run = runPoll(id, manual).finally(() => pollInFlight.delete(id));
  pollInFlight.set(id, run);
  return manual ? run.then(withIssueSyncResult) : run;
}

// A manual GitHub poll waits for its issue sync (minutes) only after its poll
// has left pollInFlight, so interval review polls keep running meanwhile.
async function withIssueSyncResult(result) {
  if (!result?.issueSync) return result;
  const { issueSync, ...rest } = result;
  const sync = await issueSync;
  return {
    ...rest,
    linksSynced: sync.synced,
    linksRecovered: sync.recovered,
    linksBackfilled: sync.backfilled,
  };
}

async function runPoll(id, manual) {
  const connector = findConnector(id);
  if (!connector.enabled && !manual) return { ok: true, skipped: 'disabled' };
  // Re-attempt this connector's previously failed events before fetching new
  // ones, so every poll cycle is also a retry cycle.
  await processRetryQueue({ connectorId: id });
  if (connector.type === 'slack') return pollSlack(connector);
  if (connector.type === 'github') return pollGithub(connector, manual);
  if (connector.type === 'vibe_events') return pollVibeEvents(connector);
  throw new Error(`poll not supported for ${connector.type}`);
}

// Read the central agent-event stream on the remote server (every signed-in
// host pushes its journal there) after the stored cursor and feed the events
// through the same ingest path as `POST /api/events` (rules, then routines,
// with receipt dedupe). The first poll only seeds the cursor at the stream's
// end so enabling the connector never replays history. Events a host tagged
// as its Autopilot's are dropped so an Autopilot turn cannot wake an Autopilot.
async function pollVibeEvents(connector) {
  const config = (connector.config ||= {});
  const vibe = findConnector(String(config.vibeConnectorId || 'vibe-default'));
  if (!vibe.enabled || vibe.type !== 'vibe_kanban')
    throw new Error('enabled Vibe connector is required');
  const kinds = Array.isArray(config.kinds) && config.kinds.length ? config.kinds : DEFAULT_KINDS;
  const limit = Math.min(Math.max(Number(config.limit) || 200, 1), 1000);
  const eventsPath = (since, pageLimit) =>
    `/v1/agent-events?since=${encodeURIComponent(since)}&kinds=${encodeURIComponent(
      kinds.join(',')
    )}&limit=${pageLimit}`;
  if (!Number.isFinite(Number(config.cursor))) {
    const page = await vibeApi(vibe, 'GET', eventsPath(Number.MAX_SAFE_INTEGER, 1));
    config.cursor = Number(page?.cursor) || 0;
    await persistState();
    return { ok: true, processed: 0, cursor: config.cursor };
  }
  let processed = 0;
  for (let pages = 0; pages < 10; pages += 1) {
    const page = await vibeApi(vibe, 'GET', eventsPath(config.cursor, limit));
    const events = Array.isArray(page?.events) ? page.events : [];
    for (const raw of events) {
      if (raw.data?.intent === 'user_report') continue;
      if (raw.autopilot && config.excludeAutopilot !== false) continue;
      const event = { ...journalEventToWorkerEvent(raw), connectorId: connector.id };
      const key = automationEventKey(event);
      if (state.eventReceipts[key]) continue;
      await processAutomationEvent(key, event);
      processed += 1;
    }
    config.cursor = Number(page?.cursor) || config.cursor;
    await persistState();
    if (events.length < limit) break;
  }
  if (processed > 0) {
    await log('info', 'vibe journal events processed', {
      connectorId: connector.id,
      processed,
    });
  }
  return { ok: true, processed, cursor: config.cursor };
}

async function pollSlack(connector) {
  const config = connector.config || {};
  if (!config.token || !config.channelId) {
    throw new Error('Slack token and channelId are required');
  }

  const params = new URLSearchParams({
    channel: config.channelId,
    oldest: String(config.cursorTs || '0'),
    inclusive: 'false',
    limit: String(config.limit || 25),
  });
  const response = await fetch(
    `https://slack.com/api/conversations.history?${params}`,
    {
      headers: { Authorization: `Bearer ${config.token}` },
    }
  );
  const body = await response.json();
  if (!body.ok)
    throw new Error(`Slack API error: ${body.error || response.status}`);

  const messages = Array.isArray(body.messages)
    ? body.messages.slice().reverse()
    : [];
  let processed = 0;
  let latestTs = config.cursorTs || '0';

  for (const message of messages) {
    if (!message.ts || message.subtype || !message.text) {
      latestTs = maxSlackTs(latestTs, message.ts || latestTs);
      continue;
    }

    const event = {
      source: 'slack',
      type: 'message',
      connectorId: connector.id,
      channelId: config.channelId,
      text: message.text,
      user: message.user || null,
      ts: message.ts,
      permalink: null,
      raw: message,
    };

    event.permalink = await slackPermalink(
      config.token,
      config.channelId,
      message.ts
    );
    await runRules(event);
    processed += 1;
    latestTs = maxSlackTs(latestTs, message.ts);
  }

  connector.config.cursorTs = latestTs;
  await persistState();
  if (processed > 0) {
    await log('info', 'slack messages processed', {
      connectorId: connector.id,
      processed,
    });
  }
  return { ok: true, processed, cursorTs: latestTs };
}

// GitHub's REST/Search APIs cap per_page at 100; clamp so a larger configured
// limit can't break the pagination loop's "last page" heuristic.
function githubPerPage(config) {
  const limit = Number(config.limit);
  if (!Number.isFinite(limit) || limit < 1) return 50;
  return Math.min(Math.floor(limit), 100);
}

function githubHeaders(token) {
  return {
    authorization: `Bearer ${token}`,
    accept: 'application/vnd.github+json',
    'content-type': 'application/json',
    'x-github-api-version': '2022-11-28',
    'user-agent': 'vibe-automation-worker',
  };
}

function githubApiBase(config) {
  return String(config.apiBase || 'https://api.github.com').replace(/\/+$/, '');
}

async function fetchGithubRepository(config, repository) {
  const parts = repository.split('/');
  if (parts.length !== 2 || parts.some((part) => !/^[a-z0-9_.-]+$/i.test(part) || part === '.' || part === '..')) return null;
  const response = await fetch(`${githubApiBase(config)}/repos/${parts.map(encodeURIComponent).join('/')}`, {
    headers: githubHeaders(config.token),
  });
  if (response.status === 404 || response.status === 410) return null;
  if (!response.ok) throw new Error(`GitHub repository identity lookup failed for ${repository}: ${response.status}`);
  const body = await response.json();
  if (!Number.isSafeInteger(body.id) || body.id <= 0)
    throw new Error(`GitHub returned no repository identity for ${repository}`);
  return body;
}

async function fetchGithubAccount(config, signal) {
  const response = await fetch(`${githubApiBase(config)}/user`, {
    headers: githubHeaders(config.token),
    signal,
  });
  if (!response.ok) throw new Error(`GitHub /user failed: ${response.status}`);
  const body = await response.json();
  if (!body.login || !Number.isSafeInteger(body.id) || body.id <= 0)
    throw new Error('GitHub /user returned no account identity');
  return { id: body.id, login: body.login };
}

async function githubLogin(connector, signal) {
  const config = connector.config || {};
  if (config.username) return String(config.username);
  const cached = githubLoginCache.get(connector.id);
  if (cached?.config === config) return cached.login;
  const account = await fetchGithubAccount(config, signal);
  config.githubActivityAccountId = account.id;
  githubLoginCache.set(connector.id, { config, login: account.login });
  return account.login;
}

// REST issue payloads omit sub-issue links, so resolve parents via GraphQL.
// Returns { issueNumber: parentNumber | null } for the given numbers.
async function githubParentMap(connector, numbers, repository) {
  const config = connector.config || {};
  if (!numbers.length) return {};
  const apiBase = String(config.apiBase || 'https://api.github.com').replace(
    /\/+$/,
    ''
  );
  const fields = numbers
    .map((n) => `i${n}: issue(number: ${n}) { parent { number } }`)
    .join(' ');
  const [owner, repoName] = String(
    repository || `${config.owner}/${config.repo}`
  ).split('/');
  const query = `query { repository(owner: ${JSON.stringify(owner)}, name: ${JSON.stringify(repoName)}) { ${fields} } }`;
  const response = await fetch(`${apiBase}/graphql`, {
    method: 'POST',
    headers: {
      ...githubHeaders(config.token),
      'content-type': 'application/json',
    },
    body: JSON.stringify({ query }),
  });
  const body = await response.json();
  const repo = body && body.data && body.data.repository;
  const map = {};
  if (repo) {
    for (const n of numbers) {
      const node = repo[`i${n}`];
      map[n] = node && node.parent ? node.parent.number : null;
    }
  }
  return map;
}

// Order so a parent is imported before its child when both are in the batch.
function orderByParent(issues) {
  const inBatch = new Set(issues.map((i) => i.number));
  const emitted = new Set();
  const result = [];
  let remaining = issues.slice();
  while (remaining.length) {
    const ready = remaining.filter((i) => {
      const p = i.__parent;
      return !p || !inBatch.has(p) || emitted.has(p);
    });
    if (!ready.length) {
      result.push(...remaining);
      break;
    }
    for (const i of ready) {
      result.push(i);
      emitted.add(i.number);
    }
    const readySet = new Set(ready);
    remaining = remaining.filter((i) => !readySet.has(i));
  }
  return result;
}

async function githubSearchPrs(
  connector,
  repository,
  qualifier,
  reviewLogin,
  { dateRange, onPr, signal } = {}
) {
  const config = connector.config;
  return searchGithubPrs({
    fetchImpl: signal
      ? (url, options) => fetch(url, { ...options, signal })
      : fetch,
    apiBase: githubApiBase(config),
    headers: githubHeaders(config.token),
    repository,
    qualifier,
    perPage: repository ? githubPerPage(config) : 100,
    reviewLogin,
    dateRange,
    onPr,
  });
}

async function pollGithubReviews(connector, login) {
  const config = connector.config;
  if (!config.reviewPrs) return { processed: 0 };
  const repositories = githubReviewRepositories(config);
  const result = await reconcileGithubReviewPrs({
    config,
    repositories,
    loadPrs: (repository) =>
      githubSearchPrs(
        connector,
        repository,
        `is:open draft:false review-requested:${login}`,
        login
      ),
    loadHead: (pr) => githubPrBranches(connector, pr.number, pr.repository),
    stillAwaiting: ({ repository, number }) =>
      githubPrAwaitingReview(connector, repository, number, login),
    findTracking: (pr, head) =>
      reconcileGithubReviewTargets(connector, { ...pr, ...head }),
    pendingRetry: (pr) => {
      const undelivered = undeliveredGithubReviewRules(connector, pr);
      const retries = undelivered.map((rule) =>
        state.retryQueue.find(
          (item) =>
            item.ruleId === rule.id &&
            item.connectorId === connector.id &&
            item.event?.type === 'pr' &&
            item.event?.url === pr.html_url
        )
      );
      return retries.length && retries.every(Boolean)
        ? `retry_${retries[0].status}`
        : null;
    },
    emit: (pr) =>
      pr.type === 'pr_review_requested'
        ? announceReviewRequested(connector, pr)
        : runRules({
            source: 'github',
            type: pr.type,
            connectorId: connector.id,
            repo: pr.repository,
            number: pr.number,
            title: pr.title,
            url: pr.html_url,
            state: pr.state,
            user: pr.user?.login || null,
            assignees: (pr.assignees || []).map((a) => a.login),
            labels: (pr.labels || []).map((l) =>
              typeof l === 'string' ? l : l.name
            ),
            body: pr.body || '',
            headRef: pr.headRef,
            baseRef: pr.baseRef,
            headSha: pr.headSha,
            previousHeadSha: pr.previousHeadSha || null,
            updatedAt: pr.updated_at,
            raw: pr,
          }),
    persist: persistState,
  });
  await log(
    result.complete && !result.missing.length ? 'info' : 'warn',
    'github review reconciliation',
    {
      connectorId: connector.id,
      repositories,
      open: result.open.length,
      missing: result.missing.length,
      complete: result.complete,
      errors: result.errors,
    }
  );
  return result;
}

function undeliveredGithubReviewRules(source, pr) {
  const key = githubIssueLinkKey(pr);
  return state.rules.filter(
    (rule) =>
      rule.enabled &&
      rule.kind !== 'condition' &&
      // Vibe runs' own events only: never a GitHub PR's delivery to await.
      rule.kind !== 'vibe_flow' &&
      rule.kind !== 'prompt_hook' &&
      shouldRunGithubIssueSyncRule(rule, { connectorId: source.id }) &&
      source.config.reviewPrRuleReceipts?.[`${key}:${rule.id}`] !==
        githubReviewRuleVersion(rule)
  );
}

// A PR's review issue belongs in the source's per-repository project, else the
// destination's own project.
function githubReviewProjectFor(source, target, repository) {
  return (
    (source && githubReviewProjectId(source.config, repository)) ||
    target.config.projectId
  );
}

// Vibe cannot move an issue and Autopilot's review ledger keys a PR to its
// issue, so a tracked review issue stays in its project while that project is
// still a configured destination; a mapping applies to newly tracked PRs.
function githubReviewProjectKept(source, target, projectId) {
  return (
    projectId === target.config.projectId ||
    Object.values(githubReviewProjectMap(source?.config || {})).includes(
      projectId
    )
  );
}

// Projects of this PR's tracked review issues at `target`.
function githubTrackedReviewProjects(source, target, repository, number) {
  const key = githubIssueLinkKey({ repository, number });
  return Object.values(source?.config.reviewPrTargets?.[key] || {})
    .filter(
      (entry) =>
        entry.connectorId === target.id &&
        githubReviewProjectKept(source, target, entry.projectId)
    )
    .map((entry) => entry.projectId);
}

async function reconcileGithubReviewTargets(source, pr) {
  const key = githubIssueLinkKey(pr);
  const entries = Object.values(source.config.reviewPrTargets?.[key] || {});
  const targets = [];
  for (const entry of entries) {
    const rule = state.rules.find((rule) => rule.id === entry.ruleId);
    if (!rule?.enabled || githubReviewRuleVersion(rule) !== entry.ruleVersion)
      continue;
    const target = state.connectors.find(
      (target) => target.id === entry.connectorId
    );
    if (
      !target ||
      !githubReviewProjectKept(source, target, entry.projectId)
    ) {
      delete source.config.reviewPrRuleReceipts?.[`${key}:${entry.ruleId}`];
      if (target?.config.reviewPrIssueMap?.[pr.html_url] === entry.issueId)
        delete target.config.reviewPrIssueMap[pr.html_url];
      if (target?.config.issueMap?.[key] === entry.issueId)
        delete target.config.issueMap[key];
      continue;
    }
    try {
      if (!target.enabled) throw new Error('Review destination is disabled');
      await ensureGithubReviewIssueReady(
        target,
        entry.issueId,
        { ...pr, repo: pr.repository, url: pr.html_url },
        entry.projectId
      );
      targets.push({ ...entry, ready: true });
    } catch (error) {
      targets.push({ ...entry, ready: false, error: errorMessage(error) });
    }
  }
  const needsDelivery = undeliveredGithubReviewRules(source, pr).length > 0;
  if (!targets.length) return null;
  return {
    issueId: targets[0].issueId,
    linked: targets.every((target) => target.ready) && !needsDelivery,
    targets,
    needsDelivery,
  };
}

// `projectId` may list several acceptable projects.
async function getGithubReviewIssue(
  connector,
  issueId,
  projectId = connector.config.projectId
) {
  if (!issueId) return null;
  let issue;
  try {
    const response = await vibeApi(
      connector,
      'GET',
      `/v1/issues/${encodeURIComponent(issueId)}`
    );
    issue = response?.data || response;
  } catch (error) {
    if (error.status === 404) return null;
    throw error;
  }
  return [].concat(projectId).includes(issue?.project_id) ? issue : null;
}

// The PR's existing review issue. An id the worker recorded or derived is
// adopted in any project this destination still uses (an issue never moves);
// a PR link only adopts within the target `projectId`, so an unrelated issue
// linked to the PR elsewhere is not taken over.
async function findGithubReviewIssue(connector, event, projectId, source) {
  const key = githubIssueLinkKey({
    repository: event.repo,
    number: event.number,
  });
  const kept = [
    ...new Set([
      connector.config.projectId,
      ...Object.values(githubReviewProjectMap(source?.config || {})),
      projectId,
    ]),
  ];
  const tracked = Object.values(source?.config.reviewPrTargets?.[key] || {})
    .filter((entry) => entry.connectorId === connector.id)
    .map((entry) => entry.issueId);
  const link = await findPullRequestLinkByUrl(connector, event.url, projectId);
  const candidates = [
    ...tracked.map((id) => [id, kept]),
    [link?.issue_id, projectId],
    [connector.config.reviewPrIssueMap?.[event.url], kept],
    [
      Object.entries(connector.config.issueMap || {}).find(
        ([sourceKey]) => sourceKey.toLowerCase() === key
      )?.[1],
      kept,
    ],
    ...kept.map((project) => [githubReviewIssueId(project, event.url), kept]),
  ];
  const seen = new Set();
  for (const [id, projects] of candidates) {
    if (!id || seen.has(id)) continue;
    seen.add(id);
    const issue = await getGithubReviewIssue(connector, id, projects);
    if (issue) return issue;
  }
  // A link elsewhere is this PR's review issue only if it carries its metadata.
  const links = await vibeApi(
    connector,
    'GET',
    `/v1/pull_request_issues?url=${encodeURIComponent(event.url)}`
  );
  for (const other of links?.pull_request_issues || []) {
    if (seen.has(other.issue_id) || !kept.includes(other.project_id)) continue;
    seen.add(other.issue_id);
    const issue = await getGithubReviewIssue(connector, other.issue_id, kept);
    const metadata = issue?.extension_metadata || {};
    if (
      String(metadata.github_repository || '').toLowerCase() === key.split('#')[0] &&
      Number(metadata.github_pr_number) === Number(event.number)
    )
      return issue;
  }
  return null;
}

// Statuses are per project. Review issues start in "To do", the only status
// whose review tag notifies.
async function githubReviewStatusId(connector, projectId) {
  const body = await vibeApi(
    connector,
    'GET',
    `/v1/project_statuses?project_id=${encodeURIComponent(projectId)}`
  );
  const statuses = (body?.project_statuses || [])
    .filter((status) => !status.hidden)
    .sort((a, b) => a.sort_order - b.sort_order);
  const status =
    statuses.find((status) => status.name.trim().toLowerCase() === 'to do') ||
    statuses[0];
  if (!status)
    throw new Error(`Review project ${projectId} has no visible status`);
  return status.id;
}

async function ensureGithubReviewIssueReady(
  connector,
  issueId,
  event,
  projectId = connector.config.projectId
) {
  const issue = await getGithubReviewIssue(connector, issueId, projectId);
  if (!issue)
    throw new Error(
      `Review issue is missing from destination project: ${issueId}`
    );
  const metadata = {
    ...issue.extension_metadata,
    github_repository: event.repo,
    github_pr_number: event.number,
    github_head_sha: event.headSha,
    github_head_ref: event.headRef,
  };
  if (
    [
      'github_repository',
      'github_pr_number',
      'github_head_sha',
      'github_head_ref',
    ].some((key) => issue.extension_metadata?.[key] !== metadata[key])
  ) {
    await vibeApi(connector, 'PATCH', `/v1/issues/${issueId}`, {
      extension_metadata: metadata,
    });
  }
  // Tag before linking. Linking an open PR moves an untagged issue to
  // "In review", and the review tag only notifies an issue still in "To do",
  // so linking first suppressed every new-review notification. The link
  // normally follows within this call; if it fails, this throws, the PR stays
  // missing and the next poll retries the link (the tag is not re-attached).
  // Until then the notification can arrive before the PR link exists.
  const tagId = await resolveVibeTag(connector, projectId, 'review');
  if (!tagId)
    throw new Error(`Review tag could not be resolved in project ${projectId}`);
  const tags = await vibeApi(
    connector,
    'GET',
    `/v1/issue_tags?issue_id=${encodeURIComponent(issueId)}`
  );
  if (!(tags?.issue_tags || []).some((tag) => tag.tag_id === tagId)) {
    try {
      await attachVibeTag(connector, issueId, tagId);
    } catch (error) {
      delete connector.config.tagMap?.[`${projectId}:review`];
      throw error;
    }
  }
  const link = await findPullRequestLinkByUrl(connector, event.url, projectId);
  if (link?.issue_id !== issueId) {
    await vibeApi(connector, 'POST', '/v1/pull_request_issues', {
      issue_id: issueId,
      url: event.url,
      number: event.number,
      status: 'open',
      merged_at: null,
      merge_commit_sha: null,
      target_branch_name: event.baseRef,
    });
  }
}

// Verify direct requests on the PR. Only an account-scoped search can
// confirm a team request when the open-PR fallback omitted it.
async function githubPrAwaitingReview(connector, repository, number, login) {
  const config = connector.config || {};
  const apiBase = String(config.apiBase || 'https://api.github.com').replace(
    /\/+$/,
    ''
  );
  const response = await fetch(
    `${apiBase}/repos/${repository}/pulls/${number}`,
    { headers: githubHeaders(config.token) }
  );
  if (response.status === 404) return false;
  if (!response.ok)
    throw new Error(
      `GitHub PR review request lookup failed for ${repository}#${number}: ${response.status}`
    );
  const pr = await response.json();
  if (pr.state !== 'open') return false;
  if (
    (pr.requested_reviewers || []).some(
      (user) => String(user?.login).toLowerCase() === login.toLowerCase()
    )
  ) return true;
  if (!pr.requested_teams?.length) return false;
  const awaiting = await githubSearchPrs(
    connector,
    repository,
    `is:open draft:false review-requested:${login}`
  );
  return awaiting.some((item) => item.number === number);
}

// Fetch a PR's head/base branch names (the issues/search payloads omit them).
async function githubPrBranches(connector, number, repository) {
  const config = connector.config || {};
  const apiBase = String(config.apiBase || 'https://api.github.com').replace(
    /\/+$/,
    ''
  );
  const response = await fetch(
    `${apiBase}/repos/${repository}/pulls/${number}`,
    { headers: githubHeaders(config.token) }
  );
  if (!response.ok)
    throw new Error(
      `GitHub PR head lookup failed for ${repository}#${number}: ${response.status}`
    );
  const pr = await response.json();
  if (!pr.head?.sha || !pr.head?.ref || !pr.base?.ref)
    throw new Error(`GitHub PR head missing for ${repository}#${number}`);
  return {
    headSha: pr.head.sha,
    headRef: pr.head.ref,
    baseRef: pr.base.ref,
  };
}

async function githubRelatedPrs(connector, login, repository, since) {
  const updatedDate = normalizeOptionalTimestamp(since)?.slice(0, 10);
  // Activity needs the overlap day's PRs, not the user's entire review history.
  const updated = updatedDate ? ` updated:>=${updatedDate}` : '';
  const prs = new Map();
  for (const qualifier of [
    `author:${login}`,
    `assignee:${login}`,
    `review-requested:${login}`,
    `reviewed-by:${login}`,
  ]) {
    for (const pr of await githubSearchPrs(
      connector,
      repository,
      `${qualifier}${updated}`
    )) {
      prs.set(githubIssueLinkKey(pr), pr);
    }
  }
  return [...prs.values()];
}

async function githubPrComments(connector, since, repository, number) {
  const config = connector.config || {};
  const apiBase = String(config.apiBase || 'https://api.github.com').replace(
    /\/+$/,
    ''
  );
  const base = `${apiBase}/repos/${repository}`;
  // Keep conditional GET URLs stable within each overlap window.
  const sinceMs = Date.parse(since);
  const readSince = number && Number.isFinite(sinceMs)
    ? new Date(Math.floor(sinceMs / GITHUB_ACTIVITY_OVERLAP_MS) * GITHUB_ACTIVITY_OVERLAP_MS).toISOString()
    : since;
  const fetchComments = async (endpoint) => {
    const comments = [];
    for (let page = 1; ; page += 1) {
      const params = new URLSearchParams({
        per_page: '100',
        page: String(page),
        sort: 'updated',
        direction: 'asc',
      });
      if (readSince) params.set('since', readSince);
      const response = await fetch(`${endpoint}?${params}`, {
        headers: githubHeaders(config.token),
      });
      const text = await response.text();
      if (!response.ok) {
        throw new Error(
          `GitHub PR comments error: ${response.status} ${text.slice(0, 200)}`
        );
      }
      const pageComments = JSON.parse(text);
      if (!Array.isArray(pageComments))
        throw new Error('Invalid GitHub comment page');
      for (const comment of pageComments) comments.push(comment);
      if (pageComments.length < 100) break;
    }
    return comments;
  };
  const [issueComments, reviewComments] = await Promise.all([
    fetchComments(`${base}/issues${number ? `/${number}` : ''}/comments`),
    fetchComments(`${base}/pulls${number ? `/${number}` : ''}/comments`),
  ]);
  return [...issueComments, ...reviewComments];
}

async function githubPrReviews(connector, prs, login, since, repository) {
  const config = connector.config || {};
  const apiBase = String(config.apiBase || 'https://api.github.com').replace(
    /\/+$/,
    ''
  );
  const base = `${apiBase}/repos/${repository}`;
  const reviewGroups = await mapWithConcurrency(prs, 4, async (pr) => {
    const reviews = [];
    for (let page = 1; ; page += 1) {
      const params = new URLSearchParams({
        per_page: '100',
        page: String(page),
      });
      const response = await fetch(
        `${base}/pulls/${pr.number}/reviews?${params}`,
        {
          headers: githubHeaders(config.token),
        }
      );
      const text = await response.text();
      if (!response.ok) {
        throw new Error(
          `GitHub PR reviews error: ${response.status} ${text.slice(0, 200)}`
        );
      }
      const pageReviews = JSON.parse(text);
      if (!Array.isArray(pageReviews))
        throw new Error('Invalid GitHub review page');
      for (const review of pageReviews) {
        if (isNotifiableReview(review, login, since)) {
          reviews.push({ pr, activity: reviewActivity(review) });
        }
      }
      if (pageReviews.length < 100) break;
    }
    return reviews;
  });
  return reviewGroups.flat();
}

function githubCommentPrNumber(comment) {
  const url = String(comment.pull_request_url || comment.issue_url || '');
  const number = Number(url.split('/').pop());
  return Number.isSafeInteger(number) && number > 0 ? number : null;
}

async function pollGithubPrComments(connector, login) {
  const config = connector.config;
  if (config.notifyPrComments === false) {
    config.prCommentErrors = [];
    return { processed: 0, seeded: 0 };
  }
  if (!config.reviewRepositories?.length)
    return pollGithubAutomaticPrActivity(connector, login);
  const primary = `${config.owner}/${config.repo}`.toLowerCase();
  const repositories = [
    ...new Set([
      primary,
      ...(config.reviewPrs ? githubReviewRepositories(config) : []),
    ]),
  ];
  const total = { processed: 0, seeded: 0, errors: [] };
  for (const repository of repositories) {
    try {
      const result = await pollGithubRepositoryPrComments(
        connector,
        login,
        repository
      );
      total.processed += result.processed;
      total.seeded += result.seeded;
    } catch (error) {
      total.errors.push({ repository, error: errorMessage(error) });
      await log('warn', 'github PR activity poll failed', {
        connectorId: connector.id,
        repository,
        error: errorMessage(error),
      });
    }
  }
  config.prCommentErrors = total.errors;
  await persistState(true);
  return total;
}

async function githubDiscoverActivityPrs(connector, login, since, pollStartedAt, onPr) {
  const errors = [];
  const end = Math.floor(Date.parse(pollStartedAt) / 1000);
  const updated = Math.floor(Date.parse(since) / 1000);
  for (const qualifier of ['involves', 'review-involves']) {
    for (const state of ['open', 'closed']) {
      try {
        await githubSearchPrs(
          connector, undefined, `is:${state} ${qualifier}:${login}`, undefined,
          { dateRange: { field: 'updated', start: updated, end }, onPr }
        );
      } catch (error) {
        errors.push({ repository: 'GitHub discovery', state, qualifier, error: errorMessage(error) });
      }
    }
  }
  return errors;
}

function githubOldestScopedActivityCursor(config) {
  const cursors = config.prCommentCursors || {};
  const primary = `${config.owner}/${config.repo}`.toLowerCase();
  const repositories = config.reviewRepositories?.length
    ? (config.reviewPrs ? [primary, ...githubReviewRepositories(config)] : [primary])
    : Object.keys(cursors);
  return [
    cursors[primary]?.cursorTs || config.prCommentCursorTs,
    ...repositories.map((repository) => cursors[repository]?.cursorTs),
  ].map((value) => normalizeOptionalTimestamp(value)).filter(Boolean).sort()[0];
}

async function pollGithubAutomaticPrActivity(connector, login) {
  const config = connector.config;
  const pollStartedAt = new Date().toISOString();
  const cursors = config.prCommentCursors || {};
  const previousCursor = githubOldestScopedActivityCursor(config);
  const overlapMs = GITHUB_ACTIVITY_OVERLAP_MS;
  const startedAt = previousCursor
    ? new Date(Date.parse(previousCursor) - overlapMs).toISOString()
    : pollStartedAt.replace(/\.\d+Z$/, '.000Z');
  const previous = config.prActivityDiscovery;
  const runtime = {
    cursorTs: previousCursor || startedAt,
    startedAt,
    ...previous,
    seen: { ...previous?.seen },
  };
  const since = new Date(
    Math.max(Date.parse(runtime.startedAt), Date.parse(runtime.cursorTs) - overlapMs)
  ).toISOString();
  const delivered = new Map();
  const receipts = new Map();
  const retry = new Map(
    (runtime.pendingPrs || []).map((pr) => [githubIssueLinkKey(pr), pr])
  );
  let processed = 0;
  const errors = await githubDiscoverActivityPrs(
    connector, login, since, pollStartedAt, ({ repository, number, html_url, title }) => {
      const pr = { repository, number, html_url, title };
      retry.set(githubIssueLinkKey(pr), pr);
    }
  );
  try {
    const batches = await mapWithConcurrency([...retry.values()], 4, async (pr) => {
      try {
        const [comments, reviews] = await Promise.all([
          githubPrComments(connector, since, pr.repository, pr.number),
          githubPrReviews(connector, [pr], login, since, pr.repository),
        ]);
        return {
          pr,
          comments: [...comments, ...reviews.map(({ activity }) => activity)],
        };
      } catch (error) {
        return { pr, error: errorMessage(error) };
      }
    });
    const legacy = new Set(
      [
        ...(config.seenPrCommentIds || []),
        ...Object.values(cursors).flatMap((cursor) => cursor.seenIds || []),
      ].map(githubLegacyPrActivityKey).filter(Boolean)
    );
    const pending = [];
    for (const { pr, comments, error } of batches) {
      if (error) {
        errors.push({ repository: pr.repository, number: pr.number, error });
        continue;
      }
      const receipt = receipts.get(pr.repository) || {
        repository: pr.repository, pullRequests: 0, events: 0,
      };
      receipts.set(pr.repository, receipt);
      receipt.pullRequests += 1;
      for (const comment of comments) {
        const at = normalizeOptionalTimestamp(comment.created_at);
        if (
          !at || at < since ||
          comment.user?.login?.toLowerCase() === login.toLowerCase()
        ) continue;
        const key = githubPrActivityKey(comment);
        if (!legacy.has(key)) pending.push({ pr, comment, key, at });
      }
      retry.delete(githubIssueLinkKey(pr));
    }
    pending.sort((a, b) => a.at.localeCompare(b.at));
    for (const { pr, comment, key, at } of pending) {
      if (runtime.seen[key]) continue;
      try {
        await emitGithubPrActivity(connector, pr, comment);
      } catch (error) {
        errors.push({ repository: pr.repository, number: pr.number, error: errorMessage(error) });
        retry.set(githubIssueLinkKey(pr), pr);
        continue;
      }
      runtime.seen[key] = at;
      const keys = delivered.get(pr.repository) || [];
      keys.push(key);
      delivered.set(pr.repository, keys);
      receipts.get(pr.repository).events += 1;
      processed += 1;
    }
  } catch (error) {
    errors.push({ repository: 'GitHub discovery', error: errorMessage(error) });
  }
  runtime.pendingPrs = [...retry.values()];
  const receipt = { ...runtime, checkedAt: pollStartedAt, complete: errors.length === 0 };
  if (!errors.length) {
    receipt.cursorTs = pollStartedAt;
    const overlap = new Date(Date.parse(pollStartedAt) - overlapMs).toISOString();
    receipt.seen = Object.fromEntries(
      Object.entries(runtime.seen).filter(([, at]) => at >= overlap)
    );
  }
  const failedRepos = new Set(errors.map((item) => item.repository));
  receipt.repositories = [...receipts.values()].filter(
    ({ repository }) => !failedRepos.has(repository)
  );
  const sharedCursors = { ...cursors };
  for (const [repository, keys] of delivered) {
    const scoped = githubScopedActivityState(config, repository);
    sharedCursors[repository] = { ...scoped, seenIds: [...(scoped.seenIds || []), ...keys] };
  }
  try {
    await persistState(true, {
      connector, config,
      values: { prActivityDiscovery: receipt, prCommentErrors: errors, prCommentCursors: sharedCursors },
    });
  } catch (error) {
    if (connector.config === config) {
      config.prCommentCursors = sharedCursors;
      config.prActivityDiscovery = { ...runtime, checkedAt: pollStartedAt, complete: false, repositories: [] };
      config.prCommentErrors = [...errors, { repository: 'GitHub persistence', error: errorMessage(error) }];
    }
    throw error;
  }
  return { processed, seeded: 0, errors };
}

function githubLegacyPrActivityKey(key) {
  if (/^(?:issue|inline|review):\d+$/.test(key)) return key;
  const match =
    /(?:\/pulls\/\d+\/reviews\/|#pullrequestreview-|(\/pulls\/comments\/|#discussion_r)|(\/issues\/comments\/|#issuecomment-))\d+:(\d+)$/.exec(key);
  if (!match) return null;
  return `${match[1] ? 'inline' : match[2] ? 'issue' : 'review'}:${match[3]}`;
}

function githubPrActivityKey(comment) {
  const kind = comment.review_state ? 'review' : comment.pull_request_url ? 'inline' : 'issue';
  return `${kind}:${comment.id}`;
}

function githubScopedActivityState(config, repository) {
  const primary = `${config.owner}/${config.repo}`.toLowerCase();
  return config.prCommentCursors?.[repository] || (repository === primary
    ? { cursorTs: config.prCommentCursorTs, seenIds: config.seenPrCommentIds }
    : {});
}

async function pollGithubRepositoryPrComments(connector, login, repository) {
  const config = connector.config || {};
  if (config.notifyPrComments === false) return { processed: 0, seeded: 0 };
  const cursors = (config.prCommentCursors ||= {});
  const runtime = (cursors[repository] ||= githubScopedActivityState(config, repository));
  const auto = config.prActivityDiscovery;
  // Automatic discovery reads individual PRs. Its cursor cannot advance a repository scan.
  const cursor = String(runtime.cursorTs || auto?.startedAt || auto?.cursorTs || '');
  const seeding = !cursor && (!runtime.seenIds?.length || auto === null);
  const pollStartedAt = new Date().toISOString();
  if (seeding) {
    runtime.cursorTs = pollStartedAt;
    runtime.startedAt = pollStartedAt.replace(/\.\d+Z$/, '.000Z');
    runtime.seenIds = [];
    return { processed: 0, seeded: 0 };
  }

  const seen = new Set((runtime.seenIds || []).map((key) => githubLegacyPrActivityKey(key) || key));
  // Search results can lag behind comment APIs. Re-read a short overlap so a
  // newly related/updated PR can appear before its comment falls behind the
  // cursor; seen IDs keep the overlap idempotent.
  const floor = normalizeOptionalTimestamp(runtime.startedAt, !runtime.cursorTs && cursor);
  if (floor) runtime.startedAt = floor;
  const cursorMs = Date.parse(cursor);
  const since = Number.isFinite(cursorMs)
    ? new Date(Math.max(cursorMs - GITHUB_ACTIVITY_OVERLAP_MS, floor ? Date.parse(floor) : -Infinity)).toISOString()
    : cursor;
  const prs = await githubRelatedPrs(connector, login, repository, since);
  const prsByNumber = new Map(prs.map((pr) => [githubIssueLinkKey(pr), pr]));
  const [comments, reviews] = await Promise.all([
    githubPrComments(connector, since, repository),
    githubPrReviews(
      connector,
      recentlyUpdatedPrs(prs, since),
      login,
      since,
      repository
    ),
  ]);
  const pending = new Map();
  const collect = (pr, comment) => {
    if (floor) {
      const createdAt = normalizeOptionalTimestamp(comment.created_at);
      if (!createdAt || createdAt < floor) return;
    }
    const key = githubPrActivityKey(comment);
    if (seen.has(key) || seen.has(`${comment.url || ''}:${comment.id}`)) return;
    if (auto?.seen?.[key] || pending.has(key)) return;
    if (comment.user?.login?.toLowerCase() === login.toLowerCase()) return;
    pending.set(key, { pr, comment });
  };

  for (const comment of comments) {
    const pr = prsByNumber.get(
      githubIssueLinkKey({ repository, number: githubCommentPrNumber(comment) })
    );
    if (pr) collect(pr, comment);
  }
  for (const { pr, activity } of reviews) {
    collect(pr, activity);
  }

  const ordered = [...pending].sort(([, a], [, b]) =>
    String(a.comment.created_at || '').localeCompare(
      String(b.comment.created_at || '')
    )
  );
  try {
    for (const [key, { pr, comment }] of ordered) {
      await emitGithubPrActivity(connector, pr, comment);
      seen.add(key);
    }
    runtime.cursorTs = pollStartedAt;
  } finally {
    // shortcut: retain compact IDs for exact handoffs, move receipts to indexed storage if state writes become a bottleneck.
    runtime.seenIds = [...seen];
  }
  return { processed: pending.size, seeded: 0 };
}

function emitGithubPrActivity(connector, pr, comment) {
  return runRules({
    source: 'github',
    type: 'pr_comment',
    connectorId: connector.id,
    repo: pr.repository,
    number: pr.number,
    title: pr.title,
    pullRequestUrl: pr.html_url,
    url: comment.html_url,
    user: comment.user ? comment.user.login : null,
    body: comment.body || '',
    createdAt: comment.created_at,
    reviewState: comment.review_state || null,
    raw: comment,
  });
}

// CI failures and base conflicts on the account's own open PRs, one wake per
// head and signal (Claude Code auto-fix parity). Same repository scope as PR
// comment activity. `prHealthHeads` remembers the heads each signal already fired
// for — not event receipts, which expire after a week and would re-wake a
// long-failing or seeded head. A row outlives a PR's absence from the search
// (a missed result, a scope change) by three days. The first poll only records.
async function pollGithubPrHealth(connector, login) {
  const rowTtlMs = 3 * 24 * 60 * 60 * 1000;
  const config = connector.config;
  if (config.watchPrHealth === false) return;
  const repositories = config.reviewRepositories?.length
    ? [
        ...new Set([
          `${config.owner}/${config.repo}`.toLowerCase(),
          ...(config.reviewPrs ? githubReviewRepositories(config) : []),
        ]),
      ]
    : [];
  const data = await githubGraphql(connector, PR_HEALTH_QUERY, {
    q: prHealthSearchQuery(login, repositories),
  });
  const nodes = data?.search?.nodes;
  if (!Array.isArray(nodes)) throw new Error('GitHub PR health search returned no nodes');
  const seeding = !config.prHealthSeededAt;
  const heads = (config.prHealthHeads ||= {});
  const now = Date.now();
  for (const pr of nodes) {
    const repository = String(pr.repository?.nameWithOwner || '').toLowerCase();
    const prKey = `${repository}#${pr.number}`;
    if (heads[prKey]) heads[prKey].seenAt = now;
    for (const signal of prHealthSignals(pr)) {
      const saved = heads[prKey]?.[signal];
      const seen = Array.isArray(saved) ? saved : saved ? [saved] : [];
      if (seen.includes(pr.headRefOid)) continue;
      if (!seeding) {
        const event = prHealthEvent({
          connectorId: connector.id,
          signal,
          repository,
          number: pr.number,
          url: pr.url,
          headSha: pr.headRefOid,
        });
        const key = automationEventKey(event);
        // A crash between the hand-off and saving the row leaves only the receipt.
        if (state.eventReceipts[key]?.status !== 'succeeded')
          await processAutomationEvent(key, event);
      }
      heads[prKey] = { ...heads[prKey], [signal]: [...seen, pr.headRefOid], seenAt: now };
      await persistState();
    }
  }
  for (const [prKey, row] of Object.entries(heads))
    if (!(row.seenAt > now - rowTtlMs)) delete heads[prKey];
  config.prHealthSeededAt ||= new Date().toISOString();
  await persistState();
}

async function pollGithub(connector, manual) {
  const config = connector.config || {};
  if (!config.token || !config.owner || !config.repo) {
    throw new Error('GitHub token, owner, and repo are required');
  }
  const apiBase = String(config.apiBase || 'https://api.github.com').replace(
    /\/+$/,
    ''
  );
  const filter = String(config.filter || 'assigned');
  const field =
    { assigned: 'assignee', created: 'creator', mentioned: 'mentioned' }[
      filter
    ] || 'assignee';
  const login = await githubLogin(connector);
  await retryPendingPullRequestLinks();
  const reviewResult = await pollGithubReviews(connector, login);
  const commentResult = await pollGithubPrComments(connector, login);
  await pollGithubPrHealth(connector, login).catch((error) =>
    log('warn', 'github PR health poll failed', {
      connectorId: connector.id,
      error: errorMessage(error),
    })
  );

  // GitHub caps per_page at 100; an unclamped larger limit would make the
  // "batch shorter than perPage -> last page" check fire after page 1 and
  // silently drop the rest (notably during backfill).
  const perPage = String(githubPerPage(config));
  const issuesUrl = `${apiBase}/repos/${config.owner}/${config.repo}/issues`;

  async function fetchPage(page, since) {
    const params = new URLSearchParams({
      state: String(config.state || 'open'),
      sort: 'updated',
      direction: 'desc',
      per_page: perPage,
      page: String(page),
    });
    params.set(field, login);
    if (since) params.set('since', since);
    const response = await fetch(`${issuesUrl}?${params}`, {
      headers: githubHeaders(config.token),
    });
    const text = await response.text();
    if (!response.ok) {
      throw new Error(
        `GitHub API error: ${response.status} ${text.slice(0, 200)}`
      );
    }
    return JSON.parse(text);
  }

  // Backfill and open assigned polls list everything (see githubIssuePollSince);
  // other polls are filtered by `since`. All paginate (bounded to 20 pages) —
  // fetching only page 1 while the cursor jumps to the newest would silently
  // drop a burst of >limit issues updated in a single interval.
  let items = [];
  const since = githubIssuePollSince(config, field);
  for (let page = 1; page <= 20; page += 1) {
    const batch = await fetchPage(page, since);
    if (!Array.isArray(batch) || !batch.length) break;
    items = items.concat(batch);
    if (batch.length < Number(perPage)) break;
  }

  // The first poll only seeds the "seen" set so enabling the connector doesn't
  // flood the board with every already-assigned issue. Set backfill:true to
  // create issues for the existing backlog instead.
  const seeding =
    !config.backfill && !config.cursorTs && (config.seenIds || []).length === 0;
  const seen = new Set(config.seenIds || []);
  const seenNumbers = new Set(config.seenNumbers || []);
  let processed = 0;
  let latest = config.cursorTs || '';

  const repository = `${config.owner}/${config.repo}`;
  // Paging a whole Project board takes over a minute on large boards, so read
  // it only on issue-sync rounds; REST still lists assigned issues every poll.
  // A seeding poll always reads it, or the board's backlog would be imported
  // by the next round instead of seeded.
  const issueSyncCheckedAt = Date.now();
  const issueSyncDue =
    seeding ||
    shouldReconcileGithubIssues({
      lastRunAt: githubIssueSyncLastRunAt.get(connector.id),
      now: issueSyncCheckedAt,
      manual,
      running: githubIssueSyncInFlight.has(connector.id),
    });
  const projectSources = new Map();
  for (const rule of issueSyncDue ? state.rules : []) {
    if (
      rule.enabled &&
      rule.kind === 'github_issue_sync' &&
      rule.config?.githubConnectorId === connector.id &&
      rule.config?.githubProjectId
    ) {
      const projectId = rule.config.githubProjectId;
      projectSources.set(
        projectId,
        projectSources.get(projectId) ||
          Boolean(rule.config.includeIssuesFromOtherRepositories)
      );
    }
  }
  for (const [projectId, includeOtherRepositories] of projectSources) {
    let projectItems;
    try {
      projectItems = await loadGithubProjectIssues(
        connector,
        projectId,
        repository,
        githubGraphql,
        {
          login,
          filter,
          state: config.state || 'open',
          includeOtherRepositories,
        }
      );
    } catch (error) {
      // A deleted project, revoked `read:project` scope, or a transient GraphQL
      // error must not wedge the whole connector poll — otherwise REST import,
      // milestone/status reconcile, and cursor persistence would be skipped
      // every cycle. Degrade to REST-only for this poll; recovers next cycle.
      await log('warn', 'github project issues load failed', {
        connectorId: connector.id,
        projectId,
        error: errorMessage(error),
      });
      continue;
    }
    items = [
      // Scoped exactly like the REST poll above — a Project board also holds
      // other people's issues, which must never be imported or written to.
      ...projectItems,
      ...items,
    ];
  }

  const reviewUrls = new Set(
    (config.reviewPrReconciliation?.open || []).map((pr) => pr.url)
  );
  const { candidates, latest: candidateLatest } = selectGithubPollCandidates({
    items: items.filter(
      (item) =>
        !item.pull_request ||
        (!reviewUrls.has(item.html_url) &&
          !config.reviewPrHeads?.[
            githubIssueLinkKey({
              repository: item.repository || repository,
              number: item.number,
            })
          ])
    ),
    seen,
    seenNumbers,
    includePullRequests: config.includePullRequests,
    latest,
  });
  latest = candidateLatest;

  const { importCandidates, seedOnly } = selectGithubImportCandidates({
    candidates,
    seeding,
  });
  for (const issue of seedOnly) markGithubIssueSeen(issue, seen, seenNumbers);
  if (importCandidates.length) {
    // REST omits the parent link; GraphQL has it. Resolve each new issue's
    // parent, then import parents before children so a child can link to its
    // parent's Vibe id within the same batch.
    const issuesByRepository = new Map();
    for (const issue of importCandidates) {
      const sourceRepository = issue.repository || repository;
      const sourceIssues = issuesByRepository.get(sourceRepository) || [];
      sourceIssues.push(issue);
      issuesByRepository.set(sourceRepository, sourceIssues);
    }
    for (const [sourceRepository, sourceIssues] of issuesByRepository) {
      const parentMap = await githubParentMap(
        connector,
        sourceIssues
          .filter((issue) => !issue.pull_request)
          .map((issue) => issue.number),
        sourceRepository
      );
      for (const issue of sourceIssues)
        issue.__parent = parentMap[issue.number] || null;
    }
    for (const issue of orderByParent(importCandidates)) {
      markGithubIssueSeen(issue, seen, seenNumbers);
      let headRef = null;
      let baseRef = null;
      if (issue.pull_request) {
        const branches = await githubPrBranches(
          connector,
          issue.number,
          issue.repository || repository
        );
        if (branches) {
          headRef = branches.headRef;
          baseRef = branches.baseRef;
        }
      }
      const event = {
        source: 'github',
        type: issue.__reviewPr ? 'pr' : 'issue',
        connectorId: connector.id,
        repo: issue.repository || repository,
        externalRepository: Boolean(issue.__externalRepository),
        number: issue.number,
        title: issue.title,
        url: issue.html_url,
        state: issue.state,
        user: issue.user ? issue.user.login : null,
        assignees: (issue.assignees || []).map((a) => a.login),
        labels: (issue.labels || []).map((l) =>
          typeof l === 'string' ? l : l.name
        ),
        body: issue.body || '',
        parentNumber: issue.__parent,
        headRef,
        baseRef,
        updatedAt: issue.updated_at,
        raw: issue,
      };
      await runRules(event);
      processed += 1;
    }
  }

  // The sync takes minutes; an interval poll leaves it running so the next
  // review poll is not stuck behind it. A manual poll hands it back as
  // issueSync, awaited once this poll has saved its seen sets (so a failed sync
  // cannot re-import the issues above) and left pollInFlight.
  let sync = null;
  if (issueSyncDue) {
    // Stamp the decision time, not now (after the board read), so rounds
    // stay about one interval apart instead of interval + board read.
    githubIssueSyncLastRunAt.set(connector.id, issueSyncCheckedAt);
    sync = startGithubIssueSync(connector);
    sync.catch((error) =>
      log('error', 'github issue links sync failed', {
        connectorId: connector.id,
        error: errorMessage(error),
      })
    );
  }
  connector.config.cursorTs = latest;
  connector.config.seenIds = Array.from(seen).slice(-1000);
  connector.config.seenNumbers = Array.from(seenNumbers).slice(-1000);
  await persistState();
  if (seeding) {
    await log(
      'info',
      'github issue seed complete (review requests reconciled separately)',
      {
        connectorId: connector.id,
        seeded: seen.size,
      }
    );
  } else if (processed > 0) {
    await log('info', 'github issues processed', {
      connectorId: connector.id,
      processed,
    });
  }
  return {
    ok: true,
    processed: processed + reviewResult.processed,
    seeded: seeding ? seen.size : 0,
    cursorTs: latest,
    reviewsProcessed: reviewResult.processed,
    reviewReconciliation: config.reviewPrReconciliation || null,
    commentsProcessed: commentResult.processed,
    commentsSeeded: commentResult.seeded,
    // Resolved into linksSynced/... by withIssueSyncResult; null on interval
    // polls, which never wait for the sync.
    issueSync: manual ? sync : null,
  };
}

async function githubGraphql(
  connector,
  query,
  variables = {},
  { fullResponse = false, signal, budgetReserve } = {}
) {
  const config = connector.config || {};
  const apiBase = String(config.apiBase || 'https://api.github.com').replace(
    /\/+$/,
    ''
  );
  const endpoint = apiBase.endsWith('/api/v3')
    ? `${apiBase.slice(0, -7)}/api/graphql`
    : 'https://api.github.com/graphql';
  const response = await fetch(endpoint, {
    method: 'POST',
    headers: {
      ...githubHeaders(config.token),
      'content-type': 'application/json',
    },
    body: JSON.stringify({ query, variables }),
    signal,
  });
  const remaining = response.headers.get('x-ratelimit-remaining');
  if (budgetReserve !== undefined && remaining !== null)
    checkGithubBudget(
      Number(remaining),
      budgetReserve,
      Number(response.headers.get('x-ratelimit-reset'))
    );
  const text = await response.text();
  if (!response.ok) {
    throw new Error(
      `GitHub GraphQL error: ${response.status} ${text.slice(0, 300)}`
    );
  }
  const body = JSON.parse(text);
  // nodes() reports each unresolvable ID as an error beside the other results;
  // such callers take the whole { data, errors } body and judge errors.
  if (fullResponse && body.data) return body;
  if (Array.isArray(body.errors) && body.errors.length) {
    throw new Error(`GitHub GraphQL error: ${body.errors[0].message}`);
  }
  return body.data;
}

async function githubProjectsMetadata(connector) {
  return loadGithubProjectsMetadata(connector, githubGraphql);
}

function parseGithubIssueUrl(value) {
  const match = String(value || '')
    .trim()
    .match(
      /^https:\/\/github\.com\/([^/]+)\/([^/]+)\/issues\/(\d+)(?:[/?#].*)?$/
    );
  if (!match) throw new Error('invalid GitHub issue URL');
  return {
    repository: `${match[1]}/${match[2]}`,
    owner: match[1],
    repo: match[2],
    number: Number(match[3]),
  };
}

async function addGithubIssueToProject(connector, projectId, contentId) {
  if (!projectId) return null;
  const data = await githubGraphql(
    connector,
    `mutation($project:ID!,$content:ID!) {
      addProjectV2ItemById(input:{projectId:$project,contentId:$content}) {
        item { id }
      }
    }`,
    { project: projectId, content: contentId }
  );
  return data?.addProjectV2ItemById?.item?.id || null;
}

async function updateGithubProjectStatus(connector, config, itemId, optionId) {
  if (
    !config.githubProjectId ||
    !config.githubStatusFieldId ||
    !itemId ||
    !optionId
  )
    return;
  await githubGraphql(
    connector,
    `mutation($project:ID!,$item:ID!,$field:ID!,$option:String!) {
      updateProjectV2ItemFieldValue(input:{
        projectId:$project,itemId:$item,fieldId:$field,
        value:{singleSelectOptionId:$option}
      }) { projectV2Item { id } }
    }`,
    {
      project: config.githubProjectId,
      item: itemId,
      field: config.githubStatusFieldId,
      option: optionId,
    }
  );
}

async function githubProjectStatusOption(connector, itemId, fieldId) {
  if (!itemId || !fieldId) return null;
  const data = await githubGraphql(
    connector,
    `query($item:ID!) {
      node(id:$item) {
        ... on ProjectV2Item {
          fieldValues(first:50) {
            nodes {
              ... on ProjectV2ItemFieldSingleSelectValue {
                optionId
                field { ... on ProjectV2SingleSelectField { id } }
              }
            }
          }
        }
      }
    }`,
    { item: itemId }
  );
  const value = (data?.node?.fieldValues?.nodes || []).find(
    (entry) => entry?.field?.id === fieldId
  );
  return value?.optionId || null;
}

function githubIssueLinkOperationKey(ruleId, issueId) {
  return `${ruleId}:${issueId}`;
}

function compactGithubIssue(issue) {
  return {
    number: issue.number,
    html_url: issue.html_url,
    node_id: issue.node_id,
    state: issue.state,
    updated_at: issue.updated_at,
    title: issue.title,
    body: issue.body ?? null,
    milestone: issue.milestone
      ? {
          number: issue.milestone.number,
          title: issue.milestone.title,
          due_on: issue.milestone.due_on ?? null,
          state: issue.milestone.state,
          closed_at: issue.milestone.closed_at ?? null,
          updated_at: issue.milestone.updated_at ?? issue.updated_at ?? null,
        }
      : null,
    pull_request: issue.pull_request ? {} : undefined,
  };
}

async function fetchGithubIssueByUrl(connector, inputUrl, allowedRepository) {
  const config = connector.config || {};
  const parsed = parseGithubIssueUrl(inputUrl);
  const expected = String(
    allowedRepository || `${config.owner}/${config.repo}`
  ).toLowerCase();
  if (parsed.repository.toLowerCase() !== expected) {
    throw new Error(`issue must belong to configured repository ${expected}`);
  }
  const response = await fetch(
    `${String(config.apiBase || 'https://api.github.com').replace(/\/+$/, '')}/repos/${parsed.repository}/issues/${parsed.number}`,
    { headers: githubHeaders(config.token) }
  );
  const text = await response.text();
  if (!response.ok) {
    throw new Error(
      `GitHub issue lookup error: ${response.status} ${text.slice(0, 300)}`
    );
  }
  const issue = JSON.parse(text);
  if (issue.pull_request)
    throw new Error('pull request URLs cannot be linked as GitHub issues');
  return compactGithubIssue(issue);
}

async function findGithubIssueByMarker(connector, marker, createdAt) {
  const config = connector.config || {};
  const apiBase = String(config.apiBase || 'https://api.github.com').replace(
    /\/+$/,
    ''
  );
  const since = new Date(
    Math.max(0, Date.parse(createdAt) - 10 * 60_000)
  ).toISOString();
  for (let page = 1; page <= 20; page += 1) {
    const params = new URLSearchParams({
      state: 'all',
      since,
      sort: 'created',
      direction: 'asc',
      per_page: '100',
      page: String(page),
    });
    const response = await fetch(
      `${apiBase}/repos/${config.owner}/${config.repo}/issues?${params}`,
      { headers: githubHeaders(config.token) }
    );
    const text = await response.text();
    if (!response.ok) {
      throw new Error(
        `GitHub issue recovery error: ${response.status} ${text.slice(0, 300)}`
      );
    }
    const issues = JSON.parse(text);
    const match = issues.find(
      (issue) =>
        !issue.pull_request && String(issue.body || '').includes(marker)
    );
    if (match) return compactGithubIssue(match);
    if (issues.length < 100) break;
  }
  return null;
}

async function createGithubIssue(connector, { title, body }) {
  const config = connector.config || {};
  const response = await fetch(
    `${String(config.apiBase || 'https://api.github.com').replace(/\/+$/, '')}/repos/${config.owner}/${config.repo}/issues`,
    {
      method: 'POST',
      headers: githubHeaders(config.token),
      body: JSON.stringify({ title, body }),
    }
  );
  const text = await response.text();
  if (!response.ok) {
    throw new Error(
      `GitHub issue create error: ${response.status} ${text.slice(0, 300)}`
    );
  }
  return compactGithubIssue(JSON.parse(text));
}

async function findGithubIssueLinkForIssue(vibe, issueId) {
  const body = await vibeApi(
    vibe,
    'GET',
    `/v1/github_issue_links?issue_id=${encodeURIComponent(issueId)}`
  );
  return body?.github_issue_links?.[0] || null;
}

// Reverse-lookup: does the board already have an issue structurally linked to
// this PR url? Used as an idempotency backstop before creating a review issue —
// see selectPullRequestLinkForProject for why the `seen` cache alone is not
// enough. Returns the connector-owned link, or null when no issue is linked yet.
async function findPullRequestLinkByUrl(vibe, url, projectId) {
  const body = await vibeApi(
    vibe,
    'GET',
    `/v1/pull_request_issues?url=${encodeURIComponent(url)}`
  );
  return selectPullRequestLinkForProject(
    body?.pull_request_issues || [],
    projectId
  );
}

async function syncGithubMilestone({
  github,
  vibe,
  projectId,
  repository,
  issueId,
  githubMilestone,
  githubIssueUpdatedAt,
  syncLink,
  milestones,
  issueMilestones,
}) {
  const allMilestones =
    milestones ??
    (await vibeApi(
      vibe,
      'GET',
      `/v1/project_milestones?project_id=${encodeURIComponent(projectId)}`
    ));
  const allIssueMilestones =
    issueMilestones ??
    (await vibeApi(
      vibe,
      'GET',
      `/v1/issue_milestones?project_id=${encodeURIComponent(projectId)}`
    ));
  // Reflect a persisted milestone back into the shared `allMilestones` cache so
  // another issue that shares this milestone later in the same reconcile reads
  // the updated row (e.g. the source repo/number just written) instead of a
  // stale copy — otherwise it would re-create the GitHub milestone (422) or
  // re-issue redundant PATCHes.
  const cacheMilestone = (updated) => {
    const cached = allMilestones.find((item) => item.id === updated.id);
    if (cached) {
      Object.assign(cached, updated);
      return cached;
    }
    allMilestones.push(updated);
    return updated;
  };
  const currentLink = allIssueMilestones.find(
    (item) => item.issue_id === issueId
  );
  let currentMilestone = currentLink
    ? allMilestones.find((item) => item.id === currentLink.milestone_id)
    : null;
  const githubNumber = githubMilestone?.number ?? null;
  const assignmentsMatch = Boolean(
    currentMilestone &&
      githubMilestone &&
      String(currentMilestone.source_repository || '').toLowerCase() ===
        repository.toLowerCase() &&
      currentMilestone.source_number === githubNumber
  );
  const decision = decideGithubMilestoneSync({
    baselineMilestoneId: syncLink?.synced_milestone_id,
    baselineGithubNumber: syncLink?.synced_github_milestone_number,
    vibeMilestoneId: currentMilestone?.id,
    githubMilestoneNumber: githubNumber,
    assignmentsMatch,
    vibeUpdatedAt: currentMilestone?.updated_at,
    githubUpdatedAt: githubMilestone?.updated_at || githubIssueUpdatedAt,
  });
  const apiBase = String(
    github?.config?.apiBase || 'https://api.github.com'
  ).replace(/\/+$/, '');

  if (decision.direction === 'to_github') {
    if (!currentMilestone) {
      const response = await fetch(
        `${apiBase}/repos/${repository}/issues/${syncLink.number}`,
        {
          method: 'PATCH',
          headers: githubHeaders(github.config.token),
          body: JSON.stringify({ milestone: null }),
        }
      );
      if (!response.ok)
        throw new Error(
          `GitHub milestone unlink error: ${response.status} ${(await response.text()).slice(0, 200)}`
        );
      return { milestoneId: null, githubNumber: null };
    }
    let targetNumber =
      String(currentMilestone.source_repository || '').toLowerCase() ===
      repository.toLowerCase()
        ? currentMilestone.source_number
        : null;
    const milestonePayload = {
      title: currentMilestone.name,
      due_on: currentMilestone.target_date,
      state: currentMilestone.completed_at ? 'closed' : 'open',
    };
    const milestoneResponse = await fetch(
      targetNumber
        ? `${apiBase}/repos/${repository}/milestones/${targetNumber}`
        : `${apiBase}/repos/${repository}/milestones`,
      {
        method: targetNumber ? 'PATCH' : 'POST',
        headers: githubHeaders(github.config.token),
        body: JSON.stringify(milestonePayload),
      }
    );
    const milestoneText = await milestoneResponse.text();
    if (!milestoneResponse.ok)
      throw new Error(
        `GitHub milestone write error: ${milestoneResponse.status} ${milestoneText.slice(0, 200)}`
      );
    const writtenMilestone = JSON.parse(milestoneText);
    targetNumber = writtenMilestone.number;
    if (!currentMilestone.source_repository) {
      const response = await vibeApi(
        vibe,
        'PATCH',
        `/v1/project_milestones/${encodeURIComponent(currentMilestone.id)}`,
        { source_repository: repository, source_number: targetNumber }
      );
      currentMilestone = cacheMilestone(response.data);
    }
    const issueResponse = await fetch(
      `${apiBase}/repos/${repository}/issues/${syncLink.number}`,
      {
        method: 'PATCH',
        headers: githubHeaders(github.config.token),
        body: JSON.stringify({ milestone: targetNumber }),
      }
    );
    if (!issueResponse.ok)
      throw new Error(
        `GitHub milestone assignment error: ${issueResponse.status} ${(await issueResponse.text()).slice(0, 200)}`
      );
    return { milestoneId: currentMilestone.id, githubNumber: targetNumber };
  }

  if (decision.direction === 'to_vibe') {
    if (!githubMilestone) {
      if (currentLink) {
        await vibeApi(
          vibe,
          'DELETE',
          `/v1/issue_milestones/${encodeURIComponent(currentLink.id)}`
        );
        const index = allIssueMilestones.indexOf(currentLink);
        if (index >= 0) allIssueMilestones.splice(index, 1);
      }
      return { milestoneId: null, githubNumber: null };
    }

    let milestone = allMilestones.find(
      (item) =>
        String(item.source_repository || '').toLowerCase() ===
          repository.toLowerCase() &&
        item.source_number === githubMilestone.number
    );
    const completedAt =
      githubMilestone.state === 'closed' ? githubMilestone.closed_at : null;
    if (!milestone) {
      const response = await vibeApi(vibe, 'POST', '/v1/project_milestones', {
        project_id: projectId,
        name: githubMilestone.title,
        start_date: null,
        target_date: githubMilestone.due_on,
        completed_at: completedAt,
        source_repository: repository,
        source_number: githubMilestone.number,
      });
      milestone = cacheMilestone(response.data);
    } else if (githubMilestoneMetaDiffers(milestone, githubMilestone)) {
      const response = await vibeApi(
        vibe,
        'PATCH',
        `/v1/project_milestones/${encodeURIComponent(milestone.id)}`,
        {
          name: githubMilestone.title,
          target_date: githubMilestone.due_on,
          completed_at: completedAt,
        }
      );
      milestone = cacheMilestone(response.data);
    }

    if (currentLink?.milestone_id !== milestone.id) {
      const response = await vibeApi(vibe, 'POST', '/v1/issue_milestones', {
        issue_id: issueId,
        milestone_id: milestone.id,
      });
      if (currentLink) Object.assign(currentLink, response.data);
      else allIssueMilestones.push(response.data);
    }
    return { milestoneId: milestone.id, githubNumber };
  }

  if (currentMilestone && githubMilestone) {
    const metadataDiffers = githubMilestoneMetaDiffers(
      currentMilestone,
      githubMilestone
    );
    if (metadataDiffers) {
      const localIsNewer =
        Date.parse(currentMilestone.updated_at || '') >
        Date.parse(githubMilestone.updated_at || githubIssueUpdatedAt || '');
      if (localIsNewer) {
        const response = await fetch(
          `${apiBase}/repos/${repository}/milestones/${githubNumber}`,
          {
            method: 'PATCH',
            headers: githubHeaders(github.config.token),
            body: JSON.stringify({
              title: currentMilestone.name,
              due_on: currentMilestone.target_date,
              state: currentMilestone.completed_at ? 'closed' : 'open',
            }),
          }
        );
        if (!response.ok)
          throw new Error(
            `GitHub milestone update error: ${response.status} ${(await response.text()).slice(0, 200)}`
          );
      } else {
        await vibeApi(
          vibe,
          'PATCH',
          `/v1/project_milestones/${encodeURIComponent(currentMilestone.id)}`,
          {
            name: githubMilestone.title,
            target_date: githubMilestone.due_on,
            completed_at:
              githubMilestone.state === 'closed'
                ? githubMilestone.closed_at
                : null,
          }
        );
      }
    }
  }
  return {
    milestoneId: currentMilestone?.id ?? null,
    githubNumber,
  };
}

function removeGithubIssueLinkOperation(key) {
  state.githubIssueLinkOperations = (
    state.githubIssueLinkOperations || []
  ).filter((operation) => operation.key !== key);
}

async function linkGithubIssue(input) {
  const key = githubIssueLinkOperationKey(
    String(input.ruleId || 'github-issue-to-vibe'),
    String(input.issueId || '')
  );
  return runSingleFlight(githubIssueLinkInFlight, key, () =>
    linkGithubIssueOnce(input, key)
  );
}

async function linkGithubIssueOnce(input, operationKey) {
  const rule = findRule(String(input.ruleId || 'github-issue-to-vibe'));
  if (rule.kind !== 'github_issue_sync')
    throw new Error('rule is not github_issue_sync');
  if (!rule.enabled) throw new Error('github issue sync rule is disabled');
  const config = rule.config || {};
  const github = findConnector(String(config.githubConnectorId || ''));
  const vibe = findConnector(String(config.vibeConnectorId || ''));
  if (!github.enabled)
    throw new Error(`GitHub connector is disabled: ${github.id}`);
  if (github.type !== 'github')
    throw new Error(`connector is not github: ${github.id}`);
  if (!vibe.enabled) throw new Error(`Vibe connector is disabled: ${vibe.id}`);
  if (vibe.type !== 'vibe_kanban') {
    throw new Error(`connector is not vibe_kanban: ${vibe.id}`);
  }
  const githubConfig = github.config || {};
  if (!githubConfig.token || !githubConfig.owner || !githubConfig.repo) {
    throw new Error('GitHub token, owner, and repo are required');
  }
  if (!vibe.config?.projectId) throw new Error('Vibe projectId is required');
  const vibeIssue = await vibeApi(
    vibe,
    'GET',
    `/v1/issues/${encodeURIComponent(input.issueId)}`,
  );
  assertGithubIssueProject(vibeIssue, vibe.config.projectId);
  const existingLink = await findGithubIssueLinkForIssue(vibe, input.issueId);
  if (existingLink) {
    removeGithubIssueLinkOperation(operationKey);
    await persistState();
    return existingLink;
  }

  const title = String(input.title || '').trim();
  if (!title) throw new Error('issue title is required');
  let operation = (state.githubIssueLinkOperations || []).find(
    (item) => item.key === operationKey,
  );
  if (!operation) {
    operation = {
      key: operationKey,
      ruleId: rule.id,
      githubConnectorId: github.id,
      vibeConnectorId: vibe.id,
      createdAt: new Date().toISOString(),
      input: cloneData(input),
      githubIssue: null,
      projectItemId: input.projectItemId || null,
    };
    state.githubIssueLinkOperations.push(operation);
    await persistState();
  } else if (!operation.githubIssue) {
    // Validation-only failures for an existing URL are safe to correct and retry.
    operation.input = cloneData(input);
    await persistState();
  }

  const effectiveInput = operation.input;
  let issue;
  try {
    issue = await ensureGithubIssueForLink({
      mode: effectiveInput.mode,
      issueId: effectiveInput.issueId,
      url: effectiveInput.url,
      title: String(effectiveInput.title || '').trim(),
      description: effectiveInput.description,
      operation,
      findCreatedIssue: (marker, createdAt) =>
        findGithubIssueByMarker(github, marker, createdAt),
      createIssue: (payload) => createGithubIssue(github, payload),
      fetchExistingIssue: (url) =>
        fetchGithubIssueByUrl(github, url, effectiveInput.repository),
      persistOperation: persistState,
    });
  } catch (error) {
    if (effectiveInput.mode === 'existing' && !operation.githubIssue) {
      removeGithubIssueLinkOperation(operationKey);
      await persistState();
    }
    throw error;
  }

  if (!operation.projectItemId && config.githubProjectId) {
    operation.projectItemId = await addGithubIssueToProject(
      github,
      config.githubProjectId,
      issue.node_id,
    );
    await persistState();
  }
  const projectItemId = operation.projectItemId || null;
  // A brand new link has no synced baseline, so the board's existing Status is
  // the source of truth. Pushing the Vibe import column here is what rewrote a
  // whole project to one column when the poll imported an existing backlog.
  let syncedStatusOptionId = null;
  let syncedVibeStatusId = effectiveInput.statusId || null;
  if (shouldSyncGithubProjectStatus(config) && projectItemId) {
    const currentOptionId = await githubProjectStatusOption(
      github,
      projectItemId,
      config.githubStatusFieldId,
    );
    const decision = decideGithubProjectStatusSync({
      statusMappings: config.statusMappings,
      vibeStatusId: effectiveInput.statusId,
      syncedVibeStatusId: null,
      githubOptionId: currentOptionId,
      syncedGithubOptionId: null,
    });
    if (decision.action === 'push') {
      await updateGithubProjectStatus(
        github,
        config,
        projectItemId,
        decision.githubOptionId,
      );
    } else if (
      decision.action === 'adopt' &&
      decision.vibeStatusId !== effectiveInput.statusId
    ) {
      await vibeApi(
        vibe,
        'PATCH',
        `/v1/issues/${encodeURIComponent(effectiveInput.issueId)}`,
        { status_id: decision.vibeStatusId },
      );
    }
    syncedStatusOptionId = decision.githubOptionId;
    syncedVibeStatusId = decision.vibeStatusId || null;
  }

  const repository =
    effectiveInput.repository || `${githubConfig.owner}/${githubConfig.repo}`;
  const created = await vibeApi(vibe, 'POST', '/v1/github_issue_links', {
    issue_id: effectiveInput.issueId,
    repository,
    number: issue.number,
    url: issue.html_url,
    github_node_id: issue.node_id,
    project_item_id: projectItemId,
    github_state: issue.state,
    github_updated_at: normalizeOptionalTimestamp(issue.updated_at),
    last_synced_vibe_updated_at: normalizeOptionalTimestamp(
      vibeIssue.updated_at,
      effectiveInput.vibeUpdatedAt,
    ),
    synced_title: String(effectiveInput.title || ''),
    synced_description:
      effectiveInput.description == null
        ? null
        : String(effectiveInput.description),
    synced_vibe_status_id: syncedVibeStatusId,
    synced_github_status_option_id: syncedStatusOptionId,
    synced_parent_issue_id: null,
    synced_milestone_id: null,
    synced_github_milestone_number: null,
  }).catch(async (error) => {
    if (error.status !== 409) throw error;
    // Links are unique per (project, repository, number): another Vibe issue of
    // this project already holds the GitHub issue, so no retry can succeed.
    removeGithubIssueLinkOperation(operationKey);
    await persistState();
    throw Object.assign(
      new Error(
        `GitHub issue ${repository}#${issue.number} is already linked to another Vibe issue`
      ),
      { alreadyLinked: true }
    );
  });
  const milestoneSync = await syncGithubMilestone({
    github,
    vibe,
    projectId: vibe.config.projectId,
    repository,
    issueId: effectiveInput.issueId,
    githubMilestone: issue.milestone,
    githubIssueUpdatedAt: issue.updated_at,
    syncLink: created.data,
  });
  await patchGithubIssueLink(vibe, created.data, {
    synced_milestone_id: milestoneSync.milestoneId,
    synced_github_milestone_number: milestoneSync.githubNumber,
  });
  removeGithubIssueLinkOperation(operationKey);
  await persistState();
  await log('info', 'github issue linked', {
    ruleId: rule.id,
    issueId: input.issueId,
    githubUrl: issue.html_url,
    created: effectiveInput.mode === 'create',
  });
  return created;
}

// Non-throwing mirror of linkGithubIssueOnce's rule/connector preconditions:
// true only when the op's rule and both connectors still exist and are enabled.
// A missing/disabled target must not spend a retry attempt (it recovers once the
// target returns); permanent misconfigurations (wrong kind/type) still fall
// through to linkIssue and exhaust normally.
function githubIssueLinkTargetAvailable(operation) {
  const rule = state.rules.find(
    (item) => item.id === String(operation.ruleId || 'github-issue-to-vibe')
  );
  if (!rule || !rule.enabled) return false;
  const config = rule.config || {};
  const github = state.connectors.find(
    (item) => item.id === String(config.githubConnectorId || '')
  );
  if (!github || !github.enabled) return false;
  const vibe = state.connectors.find(
    (item) => item.id === String(config.vibeConnectorId || '')
  );
  if (!vibe || !vibe.enabled) return false;
  return true;
}

async function retryPendingGithubIssueLinks(githubConnector) {
  const operations = state.githubIssueLinkOperations || [];
  if (!operations.length) return 0;
  const snapshot = [...operations];
  const { remaining, recovered, changed } =
    await retryPendingGithubIssueLinkOperations({
      operations: snapshot,
      connectorId: githubConnector.id,
      now: Date.now(),
      maxAttempts: RETRY_MAX_ATTEMPTS,
      retryDelay,
      linkIssue: linkGithubIssue,
      isAvailable: githubIssueLinkTargetAvailable,
      onFailure: async (operation, error) => {
        await log('warn', 'pending github issue link retry failed', {
          ruleId: operation.ruleId,
          issueId: operation.input?.issueId,
          attempts: operation.attempts,
          error: errorMessage(error),
        });
      },
      onExhausted: async (operation, error) => {
        await log('error', 'pending github issue link retry exhausted', {
          ruleId: operation.ruleId,
          issueId: operation.input?.issueId,
          attempts: operation.attempts,
          error: errorMessage(error),
        });
        await announceRetryExhausted({
          what: 'github_issue_link',
          retryId: `issue-link:${operation.input?.issueId || operation.ruleId}`,
          ruleId: operation.ruleId,
          issueId: operation.input?.issueId,
          attempts: operation.attempts,
          error: errorMessage(error),
        });
      },
    });
  if (changed) {
    // linkGithubIssue may have enqueued new ops while we were retrying; keep
    // anything that was not part of this pass.
    const seen = new Set(snapshot);
    const added = (state.githubIssueLinkOperations || []).filter(
      (operation) => !seen.has(operation)
    );
    state.githubIssueLinkOperations = [...remaining, ...added];
    await persistState();
  }
  return recovered;
}

// Re-attempt structural PR→issue links whose create POST failed during issue
// creation. Steady-state cost is a single empty-array check per poll; work
// happens only after a (rare) transient failure. See pull-request-links.mjs.
async function retryPendingPullRequestLinks() {
  const operations = state.pullRequestLinkOperations || [];
  if (!operations.length) return 0;
  const { remaining, recovered, changed } =
    await retryPendingPullRequestLinkOperations({
      operations,
      now: Date.now(),
      maxAttempts: RETRY_MAX_ATTEMPTS,
      retryDelay,
      resolveConnector: (id) => {
        const connector = state.connectors.find((item) => item.id === id);
        return connector && connector.enabled ? connector : null;
      },
      linkPr: (connector, payload) =>
        vibeApi(connector, 'POST', '/v1/pull_request_issues', payload),
      onRecovered: (op) =>
        log('info', 'vibe PR link recovered', {
          connectorId: op.vibeConnectorId,
          issueId: op.issueId,
          prUrl: op.payload?.url,
          attempts: op.attempts,
        }),
      onFailed: (op) =>
        log('warn', 'vibe PR link retry failed', {
          connectorId: op.vibeConnectorId,
          issueId: op.issueId,
          prUrl: op.payload?.url,
          attempts: op.attempts,
          error: op.lastError,
        }),
      onExhausted: async (op) => {
        await log('error', 'vibe PR link retry exhausted', {
          connectorId: op.vibeConnectorId,
          issueId: op.issueId,
          prUrl: op.payload?.url,
          attempts: op.attempts,
          error: op.lastError,
        });
        await announceRetryExhausted({
          what: 'pr_link',
          retryId: `pr-link:${op.issueId || ''}:${op.payload?.url || ''}`,
          connectorId: op.vibeConnectorId,
          issueId: op.issueId,
          prUrl: op.payload?.url,
          attempts: op.attempts,
          error: op.lastError,
        });
      },
    });
  if (changed) {
    state.pullRequestLinkOperations = remaining;
    await persistState();
  }
  return recovered;
}

async function backfillGithubIssueMapLinks({
  rule,
  github,
  vibe,
  issues,
  links,
}) {
  const repository = `${github.config.owner}/${github.config.repo}`;
  const skipped = (vibe.config.githubIssueLinkBackfillSkipped ||= []);
  const adopted = adoptLinkedGithubIssueMapEntries(vibe.config.issueMap, links);
  for (const entry of adopted) {
    await log('info', 'github issue already linked; issueMap adopted it', {
      ruleId: rule.id,
      ...entry,
    });
  }
  if (adopted.length) await persistState();
  const entries = githubIssueMapBackfillEntries({
    issueMap: vibe.config.issueMap,
    repository,
    linkedIssueIds: links.map((link) => link.issue_id),
    skippedSourceKeys: skipped,
  });
  let skipStateChanged = false;
  const result = await backfillLegacyGithubIssueLinks({
    entries,
    issues,
    repository,
    ruleId: rule.id,
    linkIssue: linkGithubIssue,
    onPullRequest: async (entry) => {
      skipped.push(entry.sourceKey);
      skipStateChanged = true;
    },
    onFailure: async (entry, issue, error) => {
      await log('warn', 'legacy github issue link backfill failed', {
        ruleId: rule.id,
        issueId: issue.id,
        sourceKey: entry.sourceKey,
        error: errorMessage(error),
      });
    },
  });
  if (skipStateChanged) await persistState();
  return result.linked;
}

// One issue sync per connector at a time. It runs outside the connector's
// poll so review polling keeps its interval. It never touches the poll's seen
// sets or cursors, and link creation is single-flighted per issue
// (linkGithubIssue), so overlapping a poll is safe. A caller arriving while a
// sync runs (a manual or seeding poll) queues a fresh one after it: the running
// sync read its links before that caller's changes.
function startGithubIssueSync(connector) {
  const running = githubIssueSyncInFlight.get(connector.id);
  const start = () =>
    runSingleFlight(githubIssueSyncInFlight, connector.id, syncTask);
  return running ? running.then(start, start) : start();
  async function syncTask() {
    const startedAt = Date.now();
    const result = await reconcileGithubIssueRules(connector);
    await persistState();
    await log('info', 'github issue links synced', {
      connectorId: connector.id,
      linksSynced: result.synced,
      linksRecovered: result.recovered,
      linksBackfilled: result.backfilled,
      durationMs: Date.now() - startedAt,
    });
    return result;
  }
}

async function reconcileGithubIssueRules(githubConnector) {
  const activeCommentKeys = new Set();
  let synced = 0;
  const recovered = await retryPendingGithubIssueLinks(githubConnector);
  let backfilled = 0;
  const ownRepository = `${githubConnector.config.owner}/${githubConnector.config.repo}`;
  const rules = state.rules.filter(
    (rule) =>
      rule.enabled &&
      rule.kind === 'github_issue_sync' &&
      rule.config?.githubConnectorId === githubConnector.id
  );
  for (const rule of rules) {
    const config = rule.config || {};
    const vibe = findConnector(String(config.vibeConnectorId || ''));
    if (!vibe.enabled || !vibe.config?.projectId) continue;
    const [linksBody, issuesBody, milestones, issueMilestones] =
      await Promise.all([
        vibeApi(
          vibe,
          'GET',
          `/v1/github_issue_links?project_id=${encodeURIComponent(vibe.config.projectId)}&include_comment_versions=${config.fields?.comments !== false}`
        ),
        vibeApi(
          vibe,
          'GET',
          `/v1/issues?project_id=${encodeURIComponent(vibe.config.projectId)}`
        ),
        vibeApi(
          vibe,
          'GET',
          `/v1/project_milestones?project_id=${encodeURIComponent(vibe.config.projectId)}`
        ),
        vibeApi(
          vibe,
          'GET',
          `/v1/issue_milestones?project_id=${encodeURIComponent(vibe.config.projectId)}`
        ),
      ]);
    const issues = new Map(
      ((issuesBody && issuesBody.issues) || []).map((issue) => [
        issue.id,
        issue,
      ])
    );
    const links = (linksBody && linksBody.github_issue_links) || [];
    const commentVersions = new Map(
      (linksBody?.comment_versions || []).map((version) => [
        version.issue_id,
        version,
      ])
    );
    const githubNodes = await loadGithubIssueNodes(
      githubConnector,
      links.filter((link) => issues.has(link.issue_id))
    );
    const repositoryMoves = githubRepositoryMoves(links, githubNodes);
    repositoryMoves.delete(ownRepository.toLowerCase());
    const unverifiedMoves = new Set();
    for (const [from, to] of repositoryMoves) {
      try {
        const original = await fetchGithubRepository(githubConnector.config, from);
        const destination = await fetchGithubRepository(githubConnector.config, to);
        if (!original || !destination) unverifiedMoves.add(from);
        if (!original || !destination || original.id !== destination.id)
          repositoryMoves.delete(from);
      } catch (error) {
        repositoryMoves.delete(from);
        unverifiedMoves.add(from);
        await log('warn', 'github repository move verification failed', {
          from,
          to,
          error: errorMessage(error),
        });
      }
    }
    // Milestones first: a move is only seen while some link still holds the
    // old name, so links wait for their repository's milestones to follow.
    const stalledMoves = await relocateGithubMilestones(
      vibe,
      milestones,
      repositoryMoves
    );
    await relocateGithubIssueLinks(
      vibe,
      links,
      githubNodes,
      ownRepository,
      new Set([...stalledMoves, ...unverifiedMoves])
    );
    const linksByIssueId = new Map(
      links.map((candidate) => [candidate.issue_id, candidate])
    );
    const linksByExternalKey = new Map(
      links.map((candidate) => [githubIssueLinkKey(candidate), candidate])
    );
    backfilled += await backfillGithubIssueMapLinks({
      rule,
      github: githubConnector,
      vibe,
      issues,
      links,
    });
    for (const link of links) {
      if (!shouldReconcileGithubIssueLink(link, rule, ownRepository)) continue;
      const vibeIssue = issues.get(link.issue_id);
      if (!vibeIssue) continue;
      if (config.fields?.comments !== false) {
        activeCommentKeys.add(
          githubCommentSyncKey(githubConnector, vibe, link)
        );
      }
      try {
        await reconcileGithubIssueLink(
          rule,
          githubConnector,
          vibe,
          link,
          vibeIssue,
          {
            linksByIssueId,
            linksByExternalKey,
            milestones,
            issueMilestones,
            commentVersion: commentVersions.get(link.issue_id),
            githubNode: githubNodes.get(link.github_node_id),
            // A link that could not move still matches its moved milestones.
            milestoneRepository:
              repositoryMoves.get(link.repository.toLowerCase()) ??
              link.repository,
          }
        );
        synced += 1;
      } catch (error) {
        await log('warn', 'github issue sync failed', {
          ruleId: rule.id,
          issueId: link.issue_id,
          githubUrl: link.url,
          error: errorMessage(error),
        });
      }
    }
  }
  for (const [key, cached] of githubCommentSyncCache) {
    if (
      cached.githubConnectorId === githubConnector.id &&
      !activeCommentKeys.has(key)
    ) {
      githubCommentSyncCache.delete(key);
    }
  }
  return { synced, recovered, backfilled };
}

// One GraphQL read per 100 links replaces a REST /parent call per link (a 404
// is never conditional, so every round paid for each one) and reveals links
// still at a moved repository's old address. Failed batches fall back to REST.
async function loadGithubIssueNodes(github, links) {
  const apiBase = String(
    github.config.apiBase || 'https://api.github.com'
  ).replace(/\/+$/, '');
  const ids = [
    ...new Set(
      links
        .map((link) => link.github_node_id)
        .filter((id) => typeof id === 'string' && id)
    ),
  ];
  const nodes = new Map();
  for (let start = 0; start < ids.length; start += 100) {
    const batch = ids.slice(start, start + 100);
    try {
      const body = await githubGraphql(
        github,
        GITHUB_ISSUE_NODES_QUERY,
        { ids: batch },
        { fullResponse: true }
      );
      for (const [id, node] of parseGithubIssueNodes(batch, body, apiBase))
        nodes.set(id, node);
    } catch (error) {
      await log('warn', 'github issue node lookup failed', {
        connectorId: github.id,
        count: batch.length,
        error: errorMessage(error),
      });
    }
  }
  return nodes;
}

// Point links at the address GitHub now serves their issue from. A link whose
// new address another link already holds keeps its old one (the server would
// answer 409); a failed PATCH is retried next round. Links at the connector's
// own repository stay put: the poll still finds issues by that name, so they
// move only after the connector's repository is updated. Links of a repository
// in `stalled` (its milestones failed to follow) stay put until they have.
async function relocateGithubIssueLinks(
  vibe,
  links,
  nodes,
  ownRepository,
  stalled = new Set()
) {
  const byKey = new Map(links.map((link) => [githubIssueLinkKey(link), link]));
  const own = String(ownRepository || '').toLowerCase();
  let heldByConnector = 0;
  for (const link of links) {
    const next = githubIssueLinkRelocation(
      link,
      nodes.get(link.github_node_id)
    );
    if (!next) continue;
    const repository = String(link.repository || '').toLowerCase();
    if (stalled.has(repository)) continue;
    if (repository === own) {
      heldByConnector += 1;
      continue;
    }
    const from = `${link.repository}#${link.number}`;
    const holder = byKey.get(githubIssueLinkKey(next));
    if (holder && holder !== link) {
      await log('warn', 'github issue link relocation skipped', {
        issueId: link.issue_id,
        from,
        to: `${next.repository}#${next.number}`,
        heldBy: holder.issue_id,
      });
      continue;
    }
    let saved;
    try {
      saved = await vibeApi(
        vibe,
        'PATCH',
        `/v1/github_issue_links/${encodeURIComponent(link.id)}`,
        next
      );
    } catch (error) {
      await log('warn', 'github issue link relocation failed', {
        issueId: link.issue_id,
        from,
        error: errorMessage(error),
      });
      continue;
    }
    // This round uses the new address either way; a server that predates
    // address updates ignores the fields, so the PATCH repeats each round.
    byKey.delete(githubIssueLinkKey(link));
    Object.assign(link, next);
    byKey.set(githubIssueLinkKey(link), link);
    await log('info', 'github issue link relocated', {
      issueId: link.issue_id,
      from,
      to: `${link.repository}#${link.number}`,
      persisted: Boolean(
        saved?.data && githubIssueLinkKey(saved.data) === githubIssueLinkKey(next)
      ),
    });
  }
  if (heldByConnector)
    await log('warn', 'github connector repository has moved', {
      repository: ownRepository,
      links: heldByConnector,
    });
}

// Milestones live in their repository, so they follow a renamed or
// transferred one; otherwise milestone sync stops matching them and would
// recreate them under the new name. Returns the old repositories (lowercase)
// with a milestone that failed to move.
async function relocateGithubMilestones(vibe, milestones, moves) {
  const stalled = new Set();
  const list = Array.isArray(milestones) ? milestones : [];
  const sourceKey = (repository, number) =>
    `${String(repository || '').toLowerCase()}#${number}`;
  const taken = new Set(
    list.map((item) => sourceKey(item?.source_repository, item?.source_number))
  );
  for (const milestone of list) {
    const from = milestone?.source_repository;
    const to = moves.get(String(from || '').toLowerCase());
    if (!to) continue;
    // A copy already made under the new name holds the slot (unique per
    // project); leave this one rather than fail the same PATCH every round.
    if (taken.has(sourceKey(to, milestone.source_number))) {
      await log('warn', 'github milestone relocation skipped', {
        milestoneId: milestone.id,
        from,
        to,
      });
      continue;
    }
    try {
      const response = await vibeApi(
        vibe,
        'PATCH',
        `/v1/project_milestones/${encodeURIComponent(milestone.id)}`,
        { source_repository: to }
      );
      Object.assign(milestone, response?.data || { source_repository: to });
    } catch (error) {
      stalled.add(String(from).toLowerCase());
      await log('warn', 'github milestone relocation failed', {
        milestoneId: milestone.id,
        from,
        to,
        error: errorMessage(error),
      });
    }
  }
  return stalled;
}

async function reconcileGithubIssueParent({
  github,
  vibe,
  apiBase,
  link,
  vibeIssue,
  external,
  linksByIssueId,
  linksByExternalKey,
  prefetchedParent,
}) {
  const vibeParentLink = vibeIssue.parent_issue_id
    ? linksByIssueId.get(vibeIssue.parent_issue_id)
    : null;
  if (vibeIssue.parent_issue_id && !vibeParentLink) return undefined;

  const requestHeaders = githubHeaders(github.config.token);
  const prefetched = prefetchedParent !== undefined;
  let githubParent = prefetched
    ? prefetchedParent
    : await fetchGithubIssueParent({
        fetchImpl: fetch,
        apiBase,
        link,
        headers: requestHeaders,
      });
  if (!githubParent && link.synced_parent_issue_id) {
    const previousParentLink = linksByIssueId.get(link.synced_parent_issue_id);
    const canConfirmRemoval = await canConfirmGithubParentRemoval({
      fetchImpl: fetch,
      apiBase,
      childLink: link,
      previousParentLink,
      headers: requestHeaders,
    });
    if (!canConfirmRemoval) return undefined;
  }
  const githubParentRepository = githubParent
    ? githubIssueRepository(githubParent)
    : null;
  if (githubParent && !githubParentRepository) return undefined;
  const githubParentLink = githubParent
    ? linksByExternalKey.get(
        githubIssueLinkKey({
          repository: githubParentRepository,
          number: githubParent.number,
        }),
      )
    : null;
  if (githubParent && !githubParentLink) return undefined;

  const decision = decideGithubParentSync({
    baselineParentIssueId: link.synced_parent_issue_id,
    vibeParentIssueId: vibeParentLink?.issue_id || null,
    githubParentIssueId: githubParentLink?.issue_id || null,
    vibeUpdatedAt: vibeIssue.updated_at,
    githubUpdatedAt: external.updated_at,
  });
  if (decision.direction === 'to_github') {
    const nextParentLink = decision.parentIssueId
      ? linksByIssueId.get(decision.parentIssueId)
      : null;
    if (
      nextParentLink &&
      !githubIssueRepositoriesShareOwner(
        nextParentLink.repository,
        link.repository,
      )
    ) {
      return undefined;
    }
    if (prefetched) {
      // The round-start batch read can be minutes old; never overwrite a
      // GitHub-side change made since. A mismatch waits for the next round.
      const current = await fetchGithubIssueParent({
        fetchImpl: fetch,
        apiBase,
        link,
        headers: requestHeaders,
      });
      if (githubIssueParentKey(current) !== githubIssueParentKey(githubParent))
        return undefined;
      githubParent = current;
    }
    await updateGithubIssueParent({
      fetchImpl: fetch,
      apiBase,
      child: external,
      currentParent: githubParent,
      nextParentLink,
      headers: requestHeaders,
    });
  } else if (decision.direction === 'to_vibe') {
    await vibeApi(
      vibe,
      'PATCH',
      `/v1/issues/${encodeURIComponent(vibeIssue.id)}`,
      { parent_issue_id: decision.parentIssueId },
    );
    vibeIssue.parent_issue_id = decision.parentIssueId;
  }
  return decision.parentIssueId;
}

// Match the server's nullable-field semantics; unknown types are sent rather
// than guessed (in particular arrays are never reordered or stringified).
function githubLinkFieldEqual(field, current, next) {
  if (next === undefined) return true;
  const clearable = [
    'synced_description',
    'synced_parent_issue_id',
    'synced_milestone_id',
    'synced_github_milestone_number',
  ];
  const coalesced = [
    'project_item_id',
    'github_state',
    'github_updated_at',
    'last_synced_vibe_updated_at',
    'synced_title',
    'synced_vibe_status_id',
    'synced_github_status_option_id',
    'comments_synced_after',
  ];
  if (next === null && coalesced.includes(field)) return true;
  if (next === null) return clearable.includes(field) && current === null;
  if (
    current == null ||
    typeof next === 'object' ||
    typeof current === 'object'
  )
    return false;
  if (
    [
      'github_updated_at',
      'last_synced_vibe_updated_at',
      'comments_synced_after',
    ].includes(field)
  ) {
    const timestamp = (value) => {
      if (
        typeof value !== 'string' ||
        !/T.*(?:Z|[+-]\d{2}:\d{2})$/i.test(value)
      )
        return null;
      const millis = Date.parse(value);
      if (!Number.isFinite(millis)) return null;
      // Date.parse truncates sub-millisecond precision; preserve it separately.
      const fraction = value.match(/\.(\d+)(?:Z|[+-]\d{2}:\d{2})$/i)?.[1] || '';
      return `${millis}:${fraction.slice(3).replace(/0+$/, '')}`;
    };
    const normalized = timestamp(next);
    return normalized !== null && normalized === timestamp(current);
  }
  if (field === 'synced_github_milestone_number') {
    const integer = (value) => {
      if (
        !['string', 'number'].includes(typeof value) ||
        !/^-?\d+$/.test(String(value))
      )
        return null;
      const number = Number(value);
      return Number.isSafeInteger(number) &&
        number >= -2147483648 &&
        number <= 2147483647
        ? number
        : null;
    };
    return integer(next) !== null && integer(next) === integer(current);
  }
  if (
    [
      'synced_vibe_status_id',
      'synced_parent_issue_id',
      'synced_milestone_id',
    ].includes(field)
  ) {
    const uuid =
      /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
    return typeof next === 'string' &&
      typeof current === 'string' &&
      uuid.test(next) &&
      uuid.test(current)
      ? next.toLowerCase() === current.toLowerCase()
      : false;
  }
  return (
    typeof next === 'string' && typeof current === 'string' && next === current
  );
}

async function patchGithubIssueLink(vibe, link, payload) {
  const changes = Object.fromEntries(
    Object.entries(payload).filter(
      ([field, value]) => !githubLinkFieldEqual(field, link[field], value),
    ),
  );
  if (!Object.keys(changes).length) return;
  return vibeApi(
    vibe,
    'PATCH',
    `/v1/github_issue_links/${encodeURIComponent(link.id)}`,
    changes,
  );
}

async function reconcileGithubIssueLink(
  rule,
  github,
  vibe,
  link,
  vibeIssue,
  {
    linksByIssueId,
    linksByExternalKey,
    milestones,
    issueMilestones,
    commentVersion,
    githubNode,
    milestoneRepository = link.repository,
  }
) {
  const config = rule.config || {};
  const syncTitle = config.fields?.title !== false;
  const syncDescription = config.fields?.description !== false;
  const apiBase = String(
    github.config.apiBase || 'https://api.github.com'
  ).replace(/\/+$/, '');
  const external = await fetchGithubIssueSnapshot(
    apiBase,
    link.repository,
    link.number,
    github.config.token
  );
  const milestoneSync = await syncGithubMilestone({
    github,
    vibe,
    projectId: vibe.config.projectId,
    repository: milestoneRepository,
    issueId: link.issue_id,
    githubMilestone: external.milestone,
    githubIssueUpdatedAt: external.updated_at,
    syncLink: link,
    milestones,
    issueMilestones,
  });
  const hasVibeMarker = String(external.body || '').includes(
    '<!-- vibe-kanban-issue:'
  );
  const externalDescription = withoutGithubIssueMarker(external.body);
  const syncedDescription = link.synced_description ?? null;
  const githubChanged =
    (syncTitle && external.title !== link.synced_title) ||
    (syncDescription && externalDescription !== syncedDescription);
  const vibeChanged =
    (syncTitle && vibeIssue.title !== link.synced_title) ||
    (syncDescription && (vibeIssue.description ?? null) !== syncedDescription);
  let title = vibeIssue.title;
  let description = vibeIssue.description ?? null;

  if (
    githubChanged &&
    (!vibeChanged ||
      Date.parse(external.updated_at) >= Date.parse(vibeIssue.updated_at))
  ) {
    if (syncTitle) title = external.title;
    if (syncDescription) description = externalDescription;
    await vibeApi(
      vibe,
      'PATCH',
      `/v1/issues/${encodeURIComponent(vibeIssue.id)}`,
      {
        ...(syncTitle ? { title } : {}),
        ...(syncDescription ? { description } : {}),
      }
    );
  } else if (vibeChanged) {
    const update = await fetch(
      `${apiBase}/repos/${link.repository}/issues/${link.number}`,
      {
        method: 'PATCH',
        headers: githubHeaders(github.config.token),
        body: JSON.stringify({
          ...(syncTitle ? { title } : {}),
          ...(syncDescription
            ? {
                body: hasVibeMarker
                  ? withGithubIssueMarker(description, vibeIssue.id)
                  : description,
              }
            : {}),
        }),
      }
    );
    if (!update.ok) {
      throw new Error(
        `GitHub issue update error: ${update.status} ${(await update.text()).slice(0, 200)}`
      );
    }
  }

  let githubStatusOption = link.synced_github_status_option_id ?? null;
  if (shouldSyncGithubProjectStatus(config)) {
    githubStatusOption = await githubProjectStatusOption(
      github,
      link.project_item_id,
      config.githubStatusFieldId
    );
    // Links written before a baseline existed (or by a legacy import) adopt the
    // board value instead of pushing the Vibe column back over it.
    const decision = decideGithubProjectStatusSync({
      statusMappings: config.statusMappings,
      vibeStatusId: vibeIssue.status_id,
      syncedVibeStatusId: link.synced_vibe_status_id ?? null,
      githubOptionId: githubStatusOption,
      syncedGithubOptionId: link.synced_github_status_option_id ?? null,
    });
    if (decision.action === 'push') {
      await updateGithubProjectStatus(
        github,
        config,
        link.project_item_id,
        decision.githubOptionId
      );
      githubStatusOption = decision.githubOptionId;
    } else if (decision.action === 'adopt') {
      if (decision.vibeStatusId !== vibeIssue.status_id) {
        await vibeApi(
          vibe,
          'PATCH',
          `/v1/issues/${encodeURIComponent(vibeIssue.id)}`,
          {
            status_id: decision.vibeStatusId,
          }
        );
      }
      vibeIssue.status_id = decision.vibeStatusId;
    }
  }

  const syncedParentIssueId = await reconcileGithubIssueParent({
    github,
    vibe,
    apiBase,
    link,
    vibeIssue,
    external,
    linksByIssueId,
    linksByExternalKey,
    prefetchedParent: githubNode?.parent,
  });

  await patchGithubIssueLink(vibe, link, {
    project_item_id: link.project_item_id,
    github_state: external.state,
    github_updated_at: external.updated_at,
    last_synced_vibe_updated_at: vibeIssue.updated_at,
    synced_title: syncTitle ? title : undefined,
    synced_description: syncDescription ? description : undefined,
    synced_vibe_status_id: vibeIssue.status_id,
    synced_github_status_option_id: githubStatusOption,
    ...(syncedParentIssueId !== undefined
      ? { synced_parent_issue_id: syncedParentIssueId }
      : {}),
    synced_milestone_id: milestoneSync.milestoneId,
    synced_github_milestone_number: milestoneSync.githubNumber,
  });

  if (config.fields?.comments !== false) {
    try {
      await reconcileGithubIssueComments(
        github,
        vibe,
        link,
        external,
        apiBase,
        commentVersion
      );
    } catch (error) {
      // Comment sync is best-effort: a failure here must not undo the title/
      // status/etc. reconcile that already persisted above.
      await log('warn', 'github comment sync failed', {
        ruleId: rule.id,
        issueId: link.issue_id,
        githubUrl: link.url,
        error: errorMessage(error),
      });
    }
  }
}

async function fetchGithubIssueSnapshot(apiBase, repository, number, token) {
  const response = await fetch(
    `${apiBase}/repos/${repository}/issues/${number}`,
    {
      headers: githubHeaders(token),
    }
  );
  const text = await response.text();
  if (!response.ok)
    throw new Error(
      `GitHub issue lookup error: ${response.status} ${text.slice(0, 200)}`
    );
  return JSON.parse(text);
}

// A missing cursor deliberately fetches all history. The immutable
// comments_synced_after is a publication cutoff, never a moving read cursor.
async function fetchGithubIssueComments(
  apiBase,
  repository,
  number,
  token,
  since
) {
  const comments = [];
  for (let page = 1; ; page += 1) {
    const params = new URLSearchParams({ per_page: '100', page: String(page) });
    if (since) params.set('since', since);
    const response = await fetch(
      `${apiBase}/repos/${repository}/issues/${number}/comments?${params}`,
      { headers: githubHeaders(token) }
    );
    const text = await response.text();
    if (!response.ok) {
      throw new Error(
        `GitHub issue comments error: ${response.status} ${text.slice(0, 200)}`
      );
    }
    const batch = JSON.parse(text);
    if (!Array.isArray(batch))
      throw new Error('Invalid GitHub comments response');
    for (const comment of batch) comments.push(comment);
    if (batch.length < 100) return comments;
  }
}

async function githubCreateIssueComment(apiBase, repository, number, token, body) {
  const response = await fetch(
    `${apiBase}/repos/${repository}/issues/${number}/comments`,
    {
      method: 'POST',
      headers: githubHeaders(token),
      body: JSON.stringify({ body }),
    }
  );
  const text = await response.text();
  if (!response.ok) {
    throw new Error(
      `GitHub create comment error: ${response.status} ${text.slice(0, 200)}`
    );
  }
  return JSON.parse(text);
}

async function githubUpdateIssueComment(
  apiBase,
  repository,
  token,
  commentId,
  body
) {
  const response = await fetch(
    `${apiBase}/repos/${repository}/issues/comments/${commentId}`,
    {
      method: 'PATCH',
      headers: githubHeaders(token),
      body: JSON.stringify({ body }),
    }
  );
  if (!response.ok) {
    const text = await response.text();
    throw new Error(
      `GitHub update comment error: ${response.status} ${text.slice(0, 200)}`
    );
  }
}

function githubCommentSyncKey(github, vibe, link) {
  return JSON.stringify([github.id, vibe.id, link.id]);
}

// Same v1 wire format as GithubIssueLinkRepository::comment_versions: UUID order,
// UTC and six fractional digits. Date alone would lose PostgreSQL microseconds.
function vibeCommentSnapshotVersion(comments) {
  const revisions = [];
  for (const comment of comments) {
    const timestamp = normalizeOptionalTimestamp(comment.updated_at);
    if (
      typeof comment.id !== 'string' ||
      !timestamp ||
      typeof comment.updated_at !== 'string'
    )
      return null;
    const fraction =
      comment.updated_at.match(/\.(\d+)(?:Z|[+-]\d{2}:\d{2})$/i)?.[1] || '';
    if (/[1-9]/.test(fraction.slice(6))) return null;
    const micros = fraction.padEnd(6, '0').slice(3, 6);
    revisions.push(
      `${comment.id.toLowerCase()}:${timestamp.slice(0, -1)}${micros}Z`
    );
  }
  return `v1:${createHash('md5').update(revisions.sort().join(',')).digest('hex')}`;
}

// Bidirectional comment reconcile for one mapped issue. Scope is the 1:1 link
// (its repository/number and issue_id); planCommentSync applies the seeding
// cutoff and echo/native filters so nothing leaks in from — or out to —
// unrelated issues, PRs, or pre-existing history.
async function reconcileGithubIssueComments(
  github,
  vibe,
  link,
  external,
  apiBase,
  commentVersion
) {
  // G1: a link should only ever point at an issue, but never sync a PR's
  // conversation as issue comments even if one slipped through.
  if (external && external.pull_request) return;
  const token = github.config.token;
  const key = githubCommentSyncKey(github, vibe, link);
  const scope = JSON.stringify([
    apiBase,
    vibe.config.baseUrl,
    link.repository,
    link.number,
    link.issue_id,
  ]);
  let cached = githubCommentSyncCache.get(key);
  if (
    cached &&
    (!normalizeOptionalTimestamp(cached.cursor) ||
      cached.scope !== scope ||
      cached.cutoff !== link.comments_synced_after ||
      cached.githubConfig !== github.config ||
      cached.vibeConfig !== vibe.config)
  ) {
    cached = undefined;
  }
  const cacheable =
    normalizeOptionalTimestamp(external.updated_at) !== null &&
    /^v1:[a-f0-9]{32}$/.test(commentVersion?.version || '') &&
    Number.isSafeInteger(commentVersion.comment_count) &&
    commentVersion.comment_count >= 0 &&
    Number.isSafeInteger(external.comments) &&
    external.comments >= 0;
  const githubUnchanged =
    cached &&
    githubLinkFieldEqual(
      'github_updated_at',
      cached.githubUpdatedAt,
      external.updated_at
    ) &&
    githubLinkFieldEqual(
      'github_updated_at',
      link.github_updated_at,
      external.updated_at
    ) &&
    cached.githubCommentCount === external.comments;
  const vibeUnchanged =
    cached && cached.vibeVersion === commentVersion?.version;
  if (
    cacheable &&
    githubUnchanged &&
    vibeUnchanged &&
    !cached.confirmChanges &&
    !cached.confirmFull
  )
    return;

  // Never checkpoint a partial page set or partially applied plan. A failed run
  // retries from full history even if the issue metadata PATCH already succeeded.
  githubCommentSyncCache.delete(key);
  const full =
    !cacheable ||
    !cached ||
    cached.confirmFull ||
    external.comments < cached.githubComments.size ||
    commentVersion.comment_count < cached.vibeComments.size;
  // Vibe deltas are verified against the complete revision, so a late commit or
  // clock skew outside this overlap triggers a full read instead of being lost.
  const cursor = new Date(Date.now() - 60_000).toISOString();

  // Push cutoff: stamped once on the link's first reconcile. It gates only the
  // vibe→GitHub push, so pre-existing internal vibe comments are never
  // retroactively published. Import is NOT gated — existing GitHub comments are
  // pulled in this same pass so the issue's discussion is immediately visible.
  let cutoff = link.comments_synced_after;
  if (!cutoff) {
    cutoff = new Date().toISOString();
    await patchGithubIssueLink(vibe, link, { comments_synced_after: cutoff });
  }

  let githubSnapshot = external;
  let vibeVersion = commentVersion;
  let githubComments;
  let vibeComments;
  let readFull;
  let paginated;
  for (let attempt = 0; attempt < 2; attempt += 1) {
    readFull = full || attempt > 0;
    const params = new URLSearchParams({ issue_id: link.issue_id });
    if (!readFull) params.set('updated_after', cached.cursor);
    // GitHub's watermark uses its own clock, not the worker's. Overlap also
    // includes same-second edits during the confirmation pass.
    const githubSince = readFull
      ? undefined
      : new Date(Date.parse(cached.githubUpdatedAt) - 60_000).toISOString();
    const [githubDelta, vibeBody] = await Promise.all([
      fetchGithubIssueComments(
        apiBase,
        link.repository,
        link.number,
        token,
        githubSince
      ),
      vibeApi(vibe, 'GET', `/v1/issue_comments?${params}`),
    ]);
    paginated = githubDelta.length >= 100;
    if (!Array.isArray(vibeBody?.issue_comments))
      throw new Error('Invalid Vibe comments response');
    // Keep old counterparts when merging deltas, but do not act on this snapshot
    // until both sources have been validated. A retry discards the entire merge.
    githubComments = new Map(readFull ? [] : cached.githubComments);
    vibeComments = new Map(readFull ? [] : cached.vibeComments);
    for (const comment of githubDelta)
      githubComments.set(String(comment.id), comment);
    for (const comment of vibeBody.issue_comments)
      vibeComments.set(String(comment.id), comment);
    const [githubAfter, versionsAfter] = await Promise.all([
      fetchGithubIssueSnapshot(apiBase, link.repository, link.number, token),
      cacheable
        ? vibeApi(
            vibe,
            'GET',
            `/v1/github_issue_links?issue_id=${encodeURIComponent(link.issue_id)}&include_comment_versions=true`
          )
        : null,
    ]);
    const vibeAfter = versionsAfter?.comment_versions?.find(
      (row) => row.issue_id === link.issue_id
    );
    const githubComplete =
      !githubAfter.pull_request &&
      normalizeOptionalTimestamp(githubAfter.updated_at) !== null &&
      Number.isSafeInteger(githubAfter.comments) &&
      githubComments.size === githubAfter.comments &&
      githubSnapshot.comments === githubAfter.comments &&
      githubLinkFieldEqual(
        'github_updated_at',
        githubSnapshot.updated_at,
        githubAfter.updated_at
      );
    const vibeComplete =
      !cacheable ||
      (vibeComments.size === vibeAfter?.comment_count &&
        vibeCommentSnapshotVersion(vibeComments.values()) ===
          vibeAfter?.version);
    githubSnapshot = githubAfter;
    vibeVersion = vibeAfter;
    if (githubComplete && vibeComplete) break;
    if (attempt === 1)
      throw new Error(
        'Comment snapshot changed or is incomplete; retry from full history'
      );
  }
  const plan = planCommentSync({
    githubComments: [...githubComments.values()],
    vibeComments: [...vibeComments.values()],
    cutoff,
  });

  for (const repair of plan.repairs) {
    await vibeApi(
      vibe,
      'PATCH',
      `/v1/issue_comments/${encodeURIComponent(repair.vibeCommentId)}`,
      { github_comment_id: repair.githubCommentId }
    );
  }
  for (const gc of plan.imports) {
    await vibeApi(vibe, 'POST', '/v1/issue_comments', {
      issue_id: link.issue_id,
      parent_id: null,
      message: withoutCommentMarker(gc.body),
      github_comment_id: String(gc.id),
      github_author_login: gc.user?.login ?? null,
    });
  }
  for (const vc of plan.pushes) {
    const created = await githubCreateIssueComment(
      apiBase,
      link.repository,
      link.number,
      token,
      withCommentMarker(vc.message, vc.id)
    );
    await vibeApi(
      vibe,
      'PATCH',
      `/v1/issue_comments/${encodeURIComponent(vc.id)}`,
      { github_comment_id: String(created.id) }
    );
  }
  for (const edit of plan.edits) {
    if (edit.direction === 'to_vibe') {
      await vibeApi(
        vibe,
        'PATCH',
        `/v1/issue_comments/${encodeURIComponent(edit.vibe.id)}`,
        { message: edit.message }
      );
    } else {
      await githubUpdateIssueComment(
        apiBase,
        link.repository,
        token,
        edit.github.id,
        withCommentMarker(edit.vibe.message, edit.vibe.id)
      );
    }
  }
  if (cacheable) {
    // GitHub timestamps have second precision. A delete+insert during paging
    // can preserve both timestamp and count. Confirm full reads and paginated
    // deltas with a full read before allowing the idle gate to close.
    const sameGithubSnapshot =
      cached &&
      githubComments.size === cached.githubComments.size &&
      [...githubComments].every(([id, comment]) => {
        const previous = cached.githubComments.get(id);
        return (
          previous &&
          previous.body === comment.body &&
          githubLinkFieldEqual(
            'github_updated_at',
            previous.updated_at,
            comment.updated_at
          )
        );
      });
    githubCommentSyncCache.set(key, {
      githubConnectorId: github.id,
      scope,
      cutoff,
      githubConfig: github.config,
      vibeConfig: vibe.config,
      githubUpdatedAt: githubSnapshot.updated_at,
      githubCommentCount: githubSnapshot.comments,
      vibeVersion: vibeVersion.version,
      cursor,
      githubComments,
      vibeComments,
      confirmFull:
        (readFull || paginated) &&
        (!cached?.confirmFull || !sameGithubSnapshot),
      confirmChanges: !githubUnchanged || !vibeUnchanged,
    });
  }
}

async function slackPermalink(token, channel, messageTs) {
  try {
    const params = new URLSearchParams({ channel, message_ts: messageTs });
    const response = await fetch(
      `https://slack.com/api/chat.getPermalink?${params}`,
      {
        headers: { Authorization: `Bearer ${token}` },
      }
    );
    const body = await response.json();
    return body.ok ? body.permalink : null;
  } catch {
    return null;
  }
}

async function runRules(event) {
  for (const rule of state.rules) {
    // Prompt hooks answer a host's spawn synchronously (/api/hooks/prompt).
    if (!rule.enabled || rule.kind === 'condition' || rule.kind === 'prompt_hook') continue;
    if (
      event.source === 'github' &&
      event.type === 'pr' &&
      state.retryQueue.some(
        (item) =>
          item.ruleId === rule.id &&
          item.connectorId === event.connectorId &&
          item.event?.type === 'pr' &&
          item.event?.url === event.url
      )
    )
      continue;
    try {
      await runRule(rule, event);
    } catch (error) {
      await log('error', 'rule failed', {
        ruleId: rule.id,
        eventSource: event.source,
        error: errorMessage(error),
      });
      // The event itself was valid (it polled successfully); the rule's side
      // effect failed. Queue it so the next poll re-attempts rather than losing
      // it — the source connector's cursor has already advanced past it.
      await enqueueRetry(rule, event, error);
    }
  }
}

// Backoff grows exponentially per attempt, capped, so a persistently failing
// item doesn't hammer the API every poll.
function retryDelay(attempts) {
  const delay = RETRY_BASE_DELAY_MS * 2 ** Math.max(0, attempts - 1);
  return Math.min(delay, RETRY_MAX_DELAY_MS);
}

async function enqueueRetry(rule, event, error) {
  event = sanitizeNotificationEvent(event);
  state.retryQueue ||= [];
  const now = Date.now();
  const item = {
    id: randomUUID(),
    ruleId: rule.id,
    connectorId: event.connectorId || null,
    source: event.source || null,
    label: event.title || event.text || event.url || null,
    event: cloneData(event),
    attempts: 1,
    maxAttempts: RETRY_MAX_ATTEMPTS,
    status: 'pending',
    lastError: errorMessage(error),
    enqueuedAt: now,
    updatedAt: now,
    nextAttemptAt: now + retryDelay(1),
  };
  state.retryQueue.push(item);
  await log('warn', 'event queued for retry', {
    retryId: item.id,
    ruleId: rule.id,
    connectorId: item.connectorId,
    attempts: item.attempts,
    maxAttempts: item.maxAttempts,
    nextAttemptAt: new Date(item.nextAttemptAt).toISOString(),
    error: item.lastError,
  });
  await persistState();
}

function removeRetryItem(id) {
  state.retryQueue = (state.retryQueue || []).filter((item) => item.id !== id);
}

// Re-run queued rule failures. Called automatically each poll (for the polling
// connector's due items) and manually via the API. `force` ignores the backoff
// timer; `includeExhausted` also retries items that already hit the cap.
async function processRetryQueue({
  connectorId = null,
  includeExhausted = false,
  force = false,
} = {}) {
  const now = Date.now();
  const summary = { retried: 0, succeeded: 0, failed: 0, exhausted: 0 };
  // Snapshot so concurrent enqueues (from a parallel poll) don't disturb iteration.
  for (const item of [...(state.retryQueue || [])]) {
    if (connectorId && item.connectorId !== connectorId) continue;
    if (item.status === 'exhausted' && !includeExhausted) continue;
    if (!force && item.status === 'pending' && (item.nextAttemptAt || 0) > now)
      continue;
    // Claim the item so a concurrent run (e.g. a manual trigger overlapping the
    // poll-driven pass) can't execute the same rule twice — there is no
    // idempotency key, so a double run means a duplicate side effect.
    if (retryInFlight.has(item.id)) continue;

    const routineId = item.ruleId.startsWith('routine:')
      ? item.ruleId.slice('routine:'.length)
      : null;
    const routine = routineId
      ? state.routines.find((entry) => entry.id === routineId)
      : null;
    const rule = state.rules.find((entry) => entry.id === item.ruleId);
    if (!rule && !routine) {
      // The rule was deleted; the item can never succeed — drop it.
      removeRetryItem(item.id);
      await log('warn', 'retry item dropped (rule missing)', {
        retryId: item.id,
        ruleId: item.ruleId,
      });
      continue;
    }
    if (rule && !rule.enabled) continue;
    if (routine && !routine.enabled) continue;
    const targetHostId = routine?.action?.targetHostId;
    if (
      routine &&
      (routineInFlight.has(routine.id) ||
        (targetHostId && routineHostInFlight.has(targetHostId)))
    ) continue;

    retryInFlight.add(item.id);
    if (routine) routineInFlight.add(routine.id);
    if (targetHostId) routineHostInFlight.add(targetHostId);
    summary.retried += 1;
    try {
      if (routine) {
        const result = await executeRoutineAction(routine, item.event);
        const run = state.routineRuns.find(
          (entry) => entry.idempotencyKey === item.event.routineIdempotencyKey
        );
        if (run) {
          run.attempts = item.attempts + 1;
          run.finishedAt = new Date().toISOString();
        }
        completeRoutineRun(routine, item.event.routineIdempotencyKey, run, result);
      } else {
        await runRule(rule, item.event);
      }
      removeRetryItem(item.id);
      summary.succeeded += 1;
      await log('info', 'retry succeeded', {
        retryId: item.id,
        ruleId: item.ruleId,
        attempts: item.attempts,
      });
    } catch (error) {
      item.attempts += 1;
      item.lastError = errorMessage(error);
      item.updatedAt = Date.now();
      if (routine && isIndeterminateActionError(item.lastError)) {
        item.attempts = item.maxAttempts;
        item.lastError = `${item.lastError}; outcome is indeterminate, review the target before running again`;
      }
      if (item.attempts >= item.maxAttempts) {
        item.status = 'exhausted';
        item.nextAttemptAt = null;
        summary.exhausted += 1;
        // A coalesced batch carries its events under `events`: one that
        // already announced an exhaustion must not announce another, or a
        // routine that keeps failing (the Autopilot's host offline) would
        // feed itself a new event every time its retries run out.
        if (!carriesRetryExhausted(item.event))
          await announceRetryExhausted({
            what: routine ? 'routine_run' : 'rule_run',
            retryId: item.id,
            ruleId: item.ruleId,
            routineId: routine?.id,
            connectorId: item.connectorId,
            attempts: item.attempts,
            error: item.lastError,
          });
        if (routine) {
          const run = state.routineRuns.find(
            (entry) =>
              entry.idempotencyKey === item.event.routineIdempotencyKey
          );
          if (run) {
            run.status = 'exhausted';
            run.error = item.lastError;
            run.attempts = item.attempts;
            run.finishedAt = new Date().toISOString();
            if (state.routineClaims[item.event.routineIdempotencyKey])
              Object.assign(state.routineClaims[item.event.routineIdempotencyKey], { status: 'exhausted', updatedAt: Date.now() });
          }
          if (deliversToAutopilot(routine))
            await releaseClaimedNotifications(routine, item.event);
        }
        await log('error', 'retry exhausted', {
          retryId: item.id,
          ruleId: item.ruleId,
          attempts: item.attempts,
          error: item.lastError,
        });
      } else {
        item.status = 'pending';
        item.nextAttemptAt = Date.now() + retryDelay(item.attempts);
        summary.failed += 1;
        await log('warn', 'retry failed', {
          retryId: item.id,
          ruleId: item.ruleId,
          attempts: item.attempts,
          error: item.lastError,
        });
      }
    } finally {
      retryInFlight.delete(item.id);
      if (routine) routineInFlight.delete(routine.id);
      if (targetHostId) routineHostInFlight.delete(targetHostId);
    }
  }
  if (summary.retried > 0) await persistState();
  summary.remaining = (state.retryQueue || []).length;
  return { ok: true, ...summary };
}

// ---- vibe flow ------------------------------------------------------------
// The `vibe_flow` rule decides each vibe run's next step (see vibe-flow.mjs)
// and asks the run's host to take it. Events arrive through the `vibe_events`
// connector; the reconciliation below reads every bridged host's runs again so
// an event lost to a restart or a dropped connection is decided all the same.

const VIBE_FLOW_TIMEOUT_MS = 60000;
const vibeFlowTimeout = () => AbortSignal.timeout(VIBE_FLOW_TIMEOUT_MS);
const vibeFlowHostCatalogs = new Map();
const vibeFlowProjects = new Map();
const vibeFlowReconciledAt = new Map();
const vibeFlowBridgeErrors = new Map();
let vibeFlowReconciling = false;

// The bridge of the host an event came from: cloud host id → its machine id
// in the owner's host catalog → `hostBridges`. Only owned, configured hosts.
async function vibeFlowBridge(connector, hostId) {
  let cached = vibeFlowHostCatalogs.get(connector.id);
  if (!cached || Date.now() - cached.at > 300000) {
    cached = {
      at: Date.now(),
      catalog: vibeApi(connector, 'GET', '/v1/hosts', undefined, undefined, undefined, vibeFlowTimeout()),
    };
    vibeFlowHostCatalogs.set(connector.id, cached);
  }
  const catalog = await cached.catalog.catch((error) => {
    vibeFlowHostCatalogs.delete(connector.id);
    throw error;
  });
  const host = catalog?.hosts?.find(
    (item) => item.id === hostId && item.access_role === 'owner'
  );
  const bridge = connector.config?.hostBridges?.[host?.machine_id];
  if (!bridge?.baseUrl) throw new Error(`vibe flow: host ${hostId} has no configured bridge`);
  return bridge.baseUrl;
}

// The cloud project of a run's issue, for its finish. Cached ten minutes.
async function vibeFlowProject(connector, taskId) {
  const cached = vibeFlowProjects.get(taskId);
  if (cached && Date.now() - cached.at < 600000) return cached.projectId;
  let projectId = null;
  try {
    const response = await vibeApi(
      connector, 'GET', `/v1/issues/${encodeURIComponent(taskId)}`,
      undefined, undefined, undefined, vibeFlowTimeout()
    );
    projectId = (response?.data || response)?.project_id || null;
  } catch (error) {
    if (error?.status !== 404) throw error;
  }
  vibeFlowProjects.set(taskId, { at: Date.now(), projectId });
  return projectId;
}

function vibeFlowConnector(settings) {
  const connector = state.connectors.find((item) => item.id === settings.connectorId);
  return connector?.enabled && connector.type === 'vibe_kanban' ? connector : null;
}

// Decide on one run's pending event and ask its host for the step. `null`
// when there was nothing to do; a refused step (409: the run moved on, a
// turn is running) is not an error — the newer state has its own event.
async function driveVibeRun(rule, connector, baseUrl, workspaceId, event, { archived = false } = {}) {
  const settings = vibeFlowSettings(rule.config);
  const finish = needsFinish(event)
    ? finishFor(settings, await vibeFlowProject(connector, event.task_id))
    : settings.defaultFinish;
  let decision = decideVibe(event, { finish, limits: settings.limits, planReview: settings.planReview }) ||
    (event.id ? { action: 'dismiss' } : null);
  if (archived) decision = forArchivedWorkspace(decision);
  if (!decision) return null;
  const request = vibeStepRequest(workspaceId, event, decision);
  try {
    await vibeApi(
      connector, 'POST', request.path, request.body, baseUrl,
      { idempotencyKey: request.key }, vibeFlowTimeout()
    );
  } catch (error) {
    if (error?.status === 409) {
      await log('info', 'vibe flow step refused', {
        ruleId: rule.id,
        workspaceId,
        action: decision.action,
        error: errorMessage(error),
      });
      return null;
    }
    throw error;
  }
  await log('info', 'vibe flow step', {
    ruleId: rule.id,
    workspaceId,
    event: event.kind,
    action: decision.action,
    kind: decision.kind,
    finish,
  });
  return decision;
}

// Never throws: a step that could not be asked for (the host unreachable or
// not bridged, its own failure) stays pending on the run, where the
// reconciliation decides on it again — not in the retry queue, whose
// exhaustion would wake the Autopilot.
async function handleVibeFlowEvent(rule, event) {
  if (event.source !== 'vibe' || !VIBE_FLOW_KINDS.includes(event.kind)) return;
  if (!event.workspaceId || !event.data?.id) return;
  const connector = vibeFlowConnector(vibeFlowSettings(rule.config));
  if (!connector) return;
  try {
    const baseUrl = await vibeFlowBridge(connector, event.hostId);
    return await driveVibeRun(rule, connector, baseUrl, event.workspaceId, event.data);
  } catch (error) {
    await log('warn', 'vibe flow: event left to reconciliation', {
      ruleId: rule.id,
      workspaceId: event.workspaceId,
      event: event.kind,
      error: errorMessage(error),
    });
    return null;
  }
}

// Every `reconcileSeconds`, per enabled rule: read each bridged host's runs,
// decide again on every event still waiting, and block runs that stopped
// moving with nothing left to answer.
async function reconcileVibeFlow(now = Date.now()) {
  if (vibeFlowReconciling) return;
  vibeFlowReconciling = true;
  try {
    for (const rule of state.rules) {
      if (!rule.enabled || rule.kind !== 'vibe_flow') continue;
      const settings = vibeFlowSettings(rule.config);
      if (now - (vibeFlowReconciledAt.get(rule.id) || 0) < settings.reconcileSeconds * 1000)
        continue;
      vibeFlowReconciledAt.set(rule.id, now);
      const connector = vibeFlowConnector(settings);
      if (!connector) continue;
      for (const [machineId, bridge] of Object.entries(connector.config?.hostBridges || {})) {
        if (!bridge?.baseUrl) continue;
        let runs;
        try {
          runs = (await vibeApi(
            connector, 'GET', '/api/automation-actions/vibe/runs',
            undefined, bridge.baseUrl, undefined, vibeFlowTimeout()
          ))?.runs;
          if (vibeFlowBridgeErrors.delete(machineId))
            await log('info', 'vibe flow: host reachable again', { ruleId: rule.id, machineId });
        } catch (error) {
          // A host asleep for hours logs once, not every few minutes.
          const message = errorMessage(error);
          if (vibeFlowBridgeErrors.get(machineId) !== message) {
            vibeFlowBridgeErrors.set(machineId, message);
            await log('warn', 'vibe flow: reading runs failed', { ruleId: rule.id, machineId, error: message });
          }
          continue;
        }
        for (const run of runs || []) {
          if (run.running) continue;
          const archived = Boolean(run.archived);
          try {
            // An event the run has moved past (it changed phase or generation
            // without a step answering it) can never be acted on: let it go.
            if (
              run.pending &&
              (run.pending.generation !== run.generation || run.pending.phase !== run.phase)
            ) {
              await driveVibeRun(rule, connector, bridge.baseUrl, run.workspace_id, {
                kind: 'vibe.outdated',
                id: run.pending.id,
                phase: run.phase,
                generation: run.generation,
              });
              run.pending = null;
            }
            if (run.pending) {
              const decided = await driveVibeRun(
                rule, connector, bridge.baseUrl, run.workspace_id, run.pending, { archived }
              );
              // Acted on, or refused: the run moved on.
              if (decided?.action !== 'dismiss') continue;
            }
            const reason = stalledReason(run, settings, now);
            if (!reason) continue;
            await driveVibeRun(rule, connector, bridge.baseUrl, run.workspace_id, {
              kind: 'vibe.stalled',
              phase: run.phase,
              generation: run.generation,
              updated_at: run.updated_at,
              reason,
            });
          } catch (error) {
            await log('warn', 'vibe flow: reconciling a run failed', {
              ruleId: rule.id,
              machineId,
              workspaceId: run.workspace_id,
              error: errorMessage(error),
            });
          }
        }
      }
    }
  } finally {
    vibeFlowReconciling = false;
  }
}

async function runRule(rule, event, conditionOnly = false, hostBinding = event) {
  // Not awaited: a slow host must not hold up the events behind this one
  // (the reconciliation covers whatever this attempt leaves undone).
  if (rule.kind === 'vibe_flow') {
    if (!conditionOnly) handleVibeFlowEvent(rule, event);
    return;
  }
  if (!shouldRunGithubIssueSyncRule(rule, event)) return;
  const source =
    event.source === 'github' && event.type === 'pr'
      ? state.connectors.find(
          (source) =>
            source.id === event.connectorId && source.type === 'github'
        )
      : null;
  const receiptKey = `${githubIssueLinkKey({ repository: event.repo, number: event.number })}:${rule.id}`;
  const version = githubReviewRuleVersion(rule);
  if (source?.config.reviewPrRuleReceipts?.[receiptKey] === version) return;
  // Hand the script a detached copy so a rule can't mutate live state/event.
  // (Hygiene, not a security boundary — vm is not a sandbox.)
  const safeEvent = cloneData(event);
  const context = {
    event: safeEvent,
    ctx: createRuleContext(rule, safeEvent, conditionOnly, hostBinding),
    console: {
      log: (...args) => log('info', 'rule console', { ruleId: rule.id, args }),
      warn: (...args) => log('warn', 'rule console', { ruleId: rule.id, args }),
      error: (...args) =>
        log('error', 'rule console', { ruleId: rule.id, args }),
    },
  };
  vm.createContext(context);
  const wrapped = `${rule.script}\n;handle(event, ctx);`;
  const script = new vm.Script(wrapped, {
    filename: `${rule.id}.js`,
    timeout: 1000,
  });
  const result = script.runInContext(context, { timeout: 1000 });
  // The vm timeout only bounds synchronous code; bound async work on the clock
  // too so a slow/hung rule cannot stall the poll loop indefinitely.
  if (result && typeof result.then === 'function') {
    await withTimeout(result, RULE_TIMEOUT_MS, `rule ${rule.id} timed out`);
  }
  if (source) {
    (source.config.reviewPrRuleReceipts ||= {})[receiptKey] = version;
    await persistState();
  }
  return result;
}

// A rule's host call goes to the host its event is bound to, after checking
// the bridge really answers as that host.
async function hostBridgeRequest(hostBinding, method, apiPath, body) {
  if (!hostBinding?.targetHostId || !hostBinding.connectorId)
    throw new Error('Host calls require a bound routine or hook');
  const connector = findConnector(hostBinding.connectorId);
  const bridge = connector.config?.hostBridges?.[hostBinding.targetHostId];
  if (!connector.enabled || connector.type !== 'vibe_kanban' || !bridge?.baseUrl)
    throw new Error('Routine host is unavailable');
  const url = new URL(apiPath, bridge.baseUrl);
  if (typeof apiPath !== 'string' || !apiPath.startsWith('/api/') ||
    url.origin !== new URL(bridge.baseUrl).origin || !url.pathname.startsWith('/api/'))
    throw new Error('Host calls require a relative /api/ path');
  const host = await vibeApi(connector, 'GET', '/api/automation-actions/status', undefined, bridge.baseUrl);
  if (host?.hostId !== hostBinding.targetHostId) throw new Error('Routine host identity mismatch');
  return vibeApi(connector, method, apiPath, method === 'GET' ? undefined : body, bridge.baseUrl);
}

async function fetchPromptHookIssue(connectorId, issueId) {
  const connector = findConnector(connectorId);
  if (!connector.enabled || connector.type !== 'vibe_kanban') return null;
  let issue;
  try {
    const response = await vibeApi(connector, 'GET', `/v1/issues/${encodeURIComponent(issueId)}`);
    issue = response?.data || response;
  } catch (error) {
    if (error.status === 404) return null;
    throw error;
  }
  if (!issue?.project_id) return null;
  const [tags, links] = await Promise.all([
    vibeApi(connector, 'GET', `/v1/tags?project_id=${encodeURIComponent(issue.project_id)}`),
    vibeApi(connector, 'GET', `/v1/issue_tags?issue_id=${encodeURIComponent(issueId)}`),
  ]);
  return issueContext(issue, tags?.tags, links?.issue_tags);
}

function createRuleContext(rule, event, conditionOnly = false, hostBinding = event) {
  const context = {
    log: (level, message, meta = {}) =>
      log(level, message, { ruleId: rule.id, ...meta }),
    connectors: cloneData(state.connectors),
    artifacts: {
      publish: (channelId, data) => artifactChannels.publish(rule.id, channelId, data, event.source === 'artifact' ? event.request_id : undefined),
      complete: (channelId, requestId, status, message) => artifactChannels.complete(rule.id, channelId, requestId, status, message),
    },
    actions: {
      vibe: {
        hostBridgeGet: (apiPath) => hostBridgeRequest(hostBinding, 'GET', apiPath),
        // Any host API call ("vk" features) on the bound host, e.g. a prompt
        // hook's event.hostId. Rules are trusted code; the path stays /api/.
        hostApi: (method, apiPath, body) =>
          hostBridgeRequest(hostBinding, String(method || 'GET').toUpperCase(), apiPath, body),
        readAgentUsage: async (agent) => {
          if (event.source !== 'routine' || !event.targetHostId || !['CLAUDE_CODE', 'CODEX'].includes(agent))
            throw new Error('Usage reads require a bound routine and a supported agent');
          const connector = findConnector(event.connectorId);
          const bridge = connector.config?.hostBridges?.[event.targetHostId];
          if (!connector.enabled || connector.type !== 'vibe_kanban' || !bridge?.baseUrl)
            throw new Error('Usage host is unavailable');
          const result = await vibeApi(connector, 'GET', `/api/agents/${agent}/usage`, undefined, bridge.baseUrl);
          return result.data;
        },
        runRoutine: async (routineId) => {
          if (event.source !== 'artifact') throw new Error('An explicit artifact request is required');
          const routine = state.routines.find((item) => item.id === routineId && item.enabled);
          if (!routine || routine.action?.targetHostId !== event.scope?.owner_host)
            throw new Error('Routine is unavailable on the bound host');
          const result = await runRoutine(routine, event, `artifact:${event.request_id}:${routineId}`);
          return { status: result.ok ? 'accepted' : 'unknown' };
        },
        createIssue: (connectorId, input) =>
          createVibeIssue(connectorId, input, event, rule),
        notifyPullRequestComment: (connectorId, input) =>
          createVibePullRequestCommentNotification(connectorId, input),
      },
      http: {
        request: async (url, options = {}) => {
          // Rule scripts send arbitrary requests; only they know what replays safely.
          const response = await globalThis.fetch(url, options);
          return {
            ok: response.ok,
            status: response.status,
            headers: Object.fromEntries(response.headers.entries()),
            body: await response.text(),
          };
        },
      },
    },
  };
  if (conditionOnly) {
    context.actions = { vibe: { hostBridgeGet: context.actions.vibe.hostBridgeGet } };
    delete context.artifacts;
  }
  return context;
}

async function createVibePullRequestCommentNotification(connectorId, input) {
  const connector = findConnector(connectorId);
  if (!connector.enabled)
    throw new Error(`Vibe connector is disabled: ${connectorId}`);
  if (connector.type !== 'vibe_kanban') {
    throw new Error(`connector is not vibe_kanban: ${connectorId}`);
  }
  const config = connector.config || {};
  if (!config.projectId) throw new Error('Vibe projectId is required');
  // The server resolves the PR within this project: prefer a tracked review
  // issue's project, else the mapped project if the PR is linked there, else
  // any project it is linked in, else the mapped project.
  const [, repository, number] =
    /\/([^/]+\/[^/]+)\/pull\/(\d+)/.exec(String(input.pullRequestUrl || '')) ||
    [];
  const sources = state.connectors.filter((item) => item.type === 'github');
  const tracked = repository
    ? sources.flatMap((source) =>
        githubTrackedReviewProjects(source, connector, repository, Number(number))
      )
    : [];
  const source = sources.find((item) =>
    githubReviewProjectId(item.config, repository)
  );
  const mapped = repository
    ? githubReviewProjectFor(source, connector, repository)
    : config.projectId;
  let projectId = tracked[0];
  if (!projectId) {
    // The server accepts an unlinked project; a failed lookup only loses the
    // notification's issue context.
    const links = repository
      ? await vibeApi(
          connector,
          'GET',
          `/v1/pull_request_issues?url=${encodeURIComponent(input.pullRequestUrl)}`
        ).then(
          (body) => body?.pull_request_issues || [],
          async (error) => {
            await log('warn', 'PR comment notification link lookup failed', {
              connectorId: connector.id,
              error: errorMessage(error),
            });
            return [];
          }
        )
      : [];
    projectId = links.some((link) => link.project_id === mapped)
      ? mapped
      : links[0]?.project_id || mapped;
  }
  return vibeApi(connector, 'POST', '/v1/notifications/pull-request-comment', {
    project_id: projectId,
    pull_request_url: String(input.pullRequestUrl || ''),
    pull_request_number: Number(input.pullRequestNumber),
    pull_request_title: String(input.pullRequestTitle || ''),
    actor_name: String(input.actorName || 'Someone'),
    comment_preview: input.commentPreview ? String(input.commentPreview) : null,
    comment_url: input.commentUrl ? String(input.commentUrl) : null,
  });
}

async function createVibeIssue(connectorId, input, event, rule) {
  const effectiveConnectorId = githubIssueSyncVibeConnectorId(
    rule,
    connectorId
  );
  const connector = findConnector(effectiveConnectorId);
  if (!connector.enabled)
    throw new Error(`Vibe connector is disabled: ${effectiveConnectorId}`);
  if (connector.type !== 'vibe_kanban') {
    throw new Error(`connector is not vibe_kanban: ${effectiveConnectorId}`);
  }

  const config = connector.config || {};
  const baseUrl = String(config.baseUrl || '').replace(/\/+$/, '');
  if (!baseUrl || !config.projectId || !config.statusId) {
    throw new Error('Vibe baseUrl, projectId, and statusId are required');
  }

  const source =
    event.type === 'pr' &&
    state.connectors.find(
      (source) => source.id === event.connectorId && source.type === 'github'
    );
  let reviewProjectId =
    event.type === 'pr' && event.url
      ? githubReviewProjectFor(source, connector, event.repo)
      : null;
  // An existing review issue keeps its project; else the mapping applies.
  const reviewIssue = reviewProjectId
    ? await findGithubReviewIssue(connector, event, reviewProjectId, source)
    : null;
  if (reviewIssue) reviewProjectId = reviewIssue.project_id;

  // A GitHub issue linked from Vibe (create/existing mode) never enters the
  // poll's seen sets, so once the user is assigned it looks new. Links are
  // unique per (project, repository, number): adopt the linked issue instead of
  // creating a copy whose link POST can only 409. A failed lookup throws, so
  // runRules queues a retry rather than risking a copy.
  // ponytail: lists every project link per candidate; add a repository+number
  // filter to the API if backfills over large projects get slow.
  if (
    rule.kind === 'github_issue_sync' &&
    event &&
    event.type === 'issue' &&
    event.url
  ) {
    const key = githubIssueLinkKey({
      repository: event.repo,
      number: event.number,
    });
    const linksBody = await vibeApi(
      connector,
      'GET',
      `/v1/github_issue_links?project_id=${encodeURIComponent(config.projectId)}`
    );
    const existingLink = (linksBody?.github_issue_links || []).find(
      (link) => githubIssueLinkKey(link) === key
    );
    if (existingLink) {
      if (input.sourceKey) {
        (connector.config.issueMap ||= {})[input.sourceKey] =
          existingLink.issue_id;
        await persistState();
      }
      await log(
        'info',
        'github issue already linked; skipping duplicate issue',
        {
          connectorId: effectiveConnectorId,
          githubUrl: event.url,
          issueId: existingLink.issue_id,
        }
      );
      return null;
    }
  }

  const payload = {
    project_id: config.projectId,
    status_id: config.statusId,
    title: String(input.title || '').trim(),
    description: input.description ? String(input.description) : null,
    priority: input.priority || null,
    start_date: null,
    target_date: null,
    completed_at: null,
    sort_order: Date.now(),
    parent_issue_id: null,
    parent_issue_sort_order: null,
    extension_metadata: {
      source: event.source,
      source_connector_id: event.connectorId,
      source_event_ts: event.ts || null,
      automation_rule_id: rule.id,
      ...(event.type === 'pr'
        ? {
            github_repository: event.repo,
            github_pr_number: event.number,
            github_head_sha: event.headSha,
            github_head_ref: event.headRef,
          }
        : {}),
      ...(input.extension_metadata || {}),
      ...(event.originRoutineId
        ? {
            origin_routine_id: event.originRoutineId,
            routine_chain: event.routineChain || [],
          }
        : {}),
    },
  };

  if (!payload.title) throw new Error('issue title is required');

  // Link to a parent issue when the source's parent was already imported — its
  // Vibe id is recorded in this connector's issueMap, keyed by source.
  const issueMap = (connector.config.issueMap =
    connector.config.issueMap || {});
  if (input.parentKey && issueMap[input.parentKey]) {
    payload.parent_issue_id = issueMap[input.parentKey];
  }

  let body;
  if (reviewIssue) body = { data: reviewIssue };
  else if (event.type === 'pr') {
    if (reviewProjectId && reviewProjectId !== config.projectId) {
      payload.project_id = reviewProjectId;
      payload.status_id = await githubReviewStatusId(connector, reviewProjectId);
    }
    payload.id = githubReviewIssueId(payload.project_id, event.url);
    try {
      body = await postVibeIssue(connector, payload, {
        ...event,
        idempotencyKey: undefined,
      });
    } catch (error) {
      const existing = await getGithubReviewIssue(
        connector,
        payload.id,
        payload.project_id
      );
      if (!existing) throw error;
      body = { data: existing };
    }
  } else body = await postVibeIssue(connector, payload, event);
  const createdId = body && body.data && body.data.id;
  if (input.sourceKey && createdId) {
    issueMap[input.sourceKey] = createdId;
    await persistState();
  }
  if (event.type === 'pr' && createdId) {
    (config.reviewPrIssueMap ||= {})[event.url] = createdId;
    const projectId = reviewProjectId || config.projectId;
    if (source) {
      const key = githubIssueLinkKey({
        repository: event.repo,
        number: event.number,
      });
      const targets = ((source.config.reviewPrTargets ||= {})[key] ||= {});
      targets[`${rule.id}:${connector.id}`] = {
        ruleId: rule.id,
        ruleVersion: githubReviewRuleVersion(rule),
        connectorId: connector.id,
        projectId,
        issueId: createdId,
      };
    }
    await persistState();
    await ensureGithubReviewIssueReady(connector, createdId, event, projectId);
    for (const name of (input.tags || []).filter(
      (name) => name && name !== 'review'
    )) {
      const tagId = await resolveVibeTag(connector, projectId, name);
      if (tagId) await attachVibeTag(connector, createdId, tagId);
    }
    return body;
  }
  const tags = Array.isArray(input.tags) ? input.tags.filter(Boolean) : [];
  if (createdId && tags.length) {
    for (const name of tags) {
      try {
        const tagId = await resolveVibeTag(connector, payload.project_id, name);
        if (tagId) await attachVibeTag(connector, createdId, tagId);
      } catch (error) {
        await log('warn', 'vibe tag failed', {
          connectorId: effectiveConnectorId,
          tag: name,
          error: errorMessage(error),
        });
      }
    }
  }
  if (
    createdId &&
    event &&
    event.type === 'issue' &&
    event.url &&
    rule.kind === 'github_issue_sync'
  ) {
    try {
      await linkGithubIssue({
        ruleId: rule.id,
        mode: 'existing',
        url: event.url,
        issueId: createdId,
        title: payload.title,
        description: payload.description,
        statusId: payload.status_id,
        vibeUpdatedAt: body?.data?.updated_at || null,
        projectItemId: event.raw?.project_item_id || null,
        repository: event.repo,
      });
    } catch (error) {
      await log('warn', 'github issue database link failed', {
        connectorId: effectiveConnectorId,
        issueId: createdId,
        githubUrl: event.url,
        error: errorMessage(error),
      });
    }
  }
  await log('info', 'vibe issue created', {
    connectorId: effectiveConnectorId,
    ruleId: rule.id,
    title: payload.title,
    parentIssueId: payload.parent_issue_id || null,
    tags,
  });
  return body;
}

// Generic Vibe remote API call with access-token auth + one 401 retry.
async function vibeApi(
  connector,
  method,
  path,
  payload,
  baseUrlOverride,
  routineMeta,
  signal,
  canSend
) {
  const config = connector.config || {};
  const baseUrl = String(baseUrlOverride || config.baseUrl || '').replace(/\/+$/, '');
  for (let attempt = 0; attempt < 2; attempt += 1) {
    signal?.throwIfAborted();
    const accessToken = await getVibeAccessToken(connector, attempt > 0, signal);
    signal?.throwIfAborted();
    if (canSend && !canSend()) return { skipped: 'dispatch cancelled' };
    const headers = { 'content-type': 'application/json' };
    if (accessToken) headers.authorization = `Bearer ${accessToken}`;
    if (config.authHeaderName && config.authHeaderValue) {
      headers[String(config.authHeaderName)] = String(config.authHeaderValue);
    }
    if (routineMeta?.originRoutineId) {
      headers['x-vibe-routine-id'] = routineMeta.originRoutineId;
      headers['x-vibe-routine-chain'] = JSON.stringify(
        routineMeta.routineChain || []
      );
    }
    if (routineMeta?.idempotencyKey) {
      headers['idempotency-key'] = routineMeta.idempotencyKey;
    }
    const response = await fetch(`${baseUrl}${path}`, {
      method,
      headers,
      signal,
      body: payload === undefined ? undefined : JSON.stringify(payload),
    });
    const text = await response.text();
    // A 401 usually means the cached token just expired; drop it and retry once.
    if (response.status === 401 && attempt === 0 && config.tokenUrl) {
      vibeTokenCache.delete(connector.id);
      await log('warn', 'vibe 401 — refreshing access token', {
        connectorId: connector.id,
      });
      continue;
    }
    if (!response.ok) {
      throw Object.assign(
        new Error(
          `Vibe ${method} ${path} failed: ${response.status} ${text.slice(0, 300)}`
        ),
        { status: response.status }
      );
    }
    if (!text) return null;
    try {
      return JSON.parse(text);
    } catch {
      return text;
    }
  }
  throw new Error(`Vibe ${method} ${path} failed after token refresh`);
}

function postVibeIssue(connector, payload, event) {
  return vibeApi(connector, 'POST', '/v1/issues', payload, undefined, event);
}

// Resolve a tag id by name within the project, creating the tag if absent.
// Scope cached tags to the project so changing a destination cannot reuse another board's tag.
async function resolveVibeTag(connector, projectId, name) {
  const tagMap = (connector.config.tagMap = connector.config.tagMap || {});
  const normalizedName = String(name).toLowerCase();
  const key = `${projectId}:${normalizedName}`;
  if (tagMap[key]) return tagMap[key];
  const list = await vibeApi(
    connector,
    'GET',
    `/v1/tags?project_id=${encodeURIComponent(projectId)}`
  );
  const tags = (list && list.tags) || [];
  let tag = tags.find((t) => String(t.name).toLowerCase() === normalizedName);
  if (!tag) {
    const created = await vibeApi(connector, 'POST', '/v1/tags', {
      project_id: projectId,
      name: String(name),
      color: '265 60% 55%',
    });
    tag = created && created.data ? created.data : created;
  }
  const id = tag && tag.id;
  if (id) {
    tagMap[key] = id;
    await persistState();
  }
  return id;
}

function attachVibeTag(connector, issueId, tagId) {
  return vibeApi(connector, 'POST', '/v1/issue_tags', {
    issue_id: issueId,
    tag_id: tagId,
  });
}

// Resolve a bearer token for the remote API. Prefer `tokenUrl` — the local Vibe
// Kanban server's /api/auth/token, which owns the refresh token and mints fresh
// access tokens — and fall back to a static `bearerToken`.
async function getVibeAccessToken(connector, forceRefresh, signal) {
  signal?.throwIfAborted();
  const config = connector.config || {};
  if (!config.tokenUrl) {
    if (config.bearerToken) return config.bearerToken;
    throw new Error('Vibe connector needs tokenUrl or bearerToken');
  }
  const SKEW_MS = 15000;
  const cached = vibeTokenCache.get(connector.id);
  if (!forceRefresh && cached && cached.expMs - SKEW_MS > Date.now()) {
    return cached.token;
  }
  let inflight = vibeTokenInflight.get(connector.id);
  if (!inflight) {
    inflight = fetchVibeAccessToken(connector).finally(() => {
      vibeTokenInflight.delete(connector.id);
    });
    vibeTokenInflight.set(connector.id, inflight);
  }
  if (!signal) return inflight;
  // The refresh is shared, so a caller can stop waiting without cancelling its peers.
  let onAbort;
  try {
    const aborted = new Promise((_, reject) => {
      onAbort = () => reject(signal.reason);
      signal.addEventListener('abort', onAbort, { once: true });
      signal.throwIfAborted();
    });
    return await Promise.race([inflight, aborted]);
  } finally {
    signal.removeEventListener('abort', onAbort);
  }
}

async function fetchVibeAccessToken(connector) {
  const config = connector.config || {};
  const response = await fetch(String(config.tokenUrl), {
    headers: { accept: 'application/json' },
  });
  const text = await response.text();
  if (!response.ok) {
    throw new Error(
      `token endpoint failed: ${response.status} ${text.slice(0, 200)}`
    );
  }
  let body;
  try {
    body = JSON.parse(text);
  } catch {
    throw new Error('token endpoint returned non-JSON');
  }
  const data = body && body.data ? body.data : body;
  const token = data && data.access_token;
  if (!token) throw new Error('token endpoint returned no access_token');
  const expMs = data.expires_at ? Date.parse(data.expires_at) : jwtExpMs(token);
  vibeTokenCache.set(connector.id, { token, expMs: expMs || 0 });
  return token;
}

function jwtExpMs(jwt) {
  try {
    const part = String(jwt).split('.')[1];
    const json = JSON.parse(Buffer.from(part, 'base64url').toString('utf8'));
    return typeof json.exp === 'number' ? json.exp * 1000 : 0;
  } catch {
    return 0;
  }
}

async function readBodyJson(req) {
  const text = await readBody(req);
  if (!text) return {};
  return JSON.parse(text);
}

async function readBody(req) {
  let size = 0;
  const chunks = [];
  for await (const chunk of req) {
    size += chunk.length;
    if (size > MAX_BODY_BYTES) {
      const error = new Error('request body too large');
      error.statusCode = 413;
      throw error;
    }
    chunks.push(chunk);
  }
  return Buffer.concat(chunks).toString('utf8');
}

async function readJson(filePath, fallback) {
  try {
    return JSON.parse(await fs.readFile(filePath, 'utf8'));
  } catch (error) {
    if (error.code === 'ENOENT') return structuredClone(fallback);
    throw error;
  }
}

async function persistState(strict = false, connectorUpdate) {
  const content = JSON.stringify(state, null, 2);
  const current = ({ connector, config }) =>
    state.connectors.includes(connector) && connector.config === config;
  const earlier = [...githubActivityWrites].filter(current);
  if (!connectorUpdate && !earlier.length) {
    await enqueueWrite(STATE_PATH, content, strict);
    return;
  }
  if (connectorUpdate) githubActivityWrites.add(connectorUpdate);
  try {
    await enqueueWrite(STATE_PATH, () => {
      if (connectorUpdate && !current(connectorUpdate))
        throw new Error('Connector configuration changed while saving poll state');
      // Apply receipts committed ahead of this write without changing the rest of its queued snapshot.
      const updates = earlier.filter((update) => update.committed);
      if (connectorUpdate) updates.push(connectorUpdate);
      if (!updates.length) return content;
      const snapshot = JSON.parse(content);
      for (const { connector, values } of updates) {
        const target = snapshot.connectors.find((item) => item.id === connector.id);
        Object.assign(target.config, values);
      }
      return JSON.stringify(snapshot, null, 2);
    }, strict, () => {
      if (connectorUpdate && current(connectorUpdate)) {
        Object.assign(connectorUpdate.config, connectorUpdate.values);
        connectorUpdate.committed = true;
      }
    });
  } finally {
    if (connectorUpdate) githubActivityWrites.delete(connectorUpdate);
  }
}

// Logs are written from hot poll loops; coalesce the full-file rewrites into at
// most one flush per second instead of one disk write per log line.
function scheduleLogFlush() {
  logsDirty = true;
  if (logFlushTimer) return;
  logFlushTimer = setTimeout(() => {
    logFlushTimer = null;
    if (!logsDirty) return;
    logsDirty = false;
    enqueueWrite(LOG_PATH, JSON.stringify(logs, null, 2));
  }, 1000);
  if (typeof logFlushTimer.unref === 'function') logFlushTimer.unref();
}

function enqueueWrite(filePath, content, strict = false, afterWrite) {
  // Keep the chain alive: one rejected write must not permanently stall every
  // future persist. Artifact dispatch claims must report failures to the caller.
  // Shadow I/O has its own queue so it cannot hold delivery's durable claim.
  const shadowIo = filePath === AUTOPILOT_TRIAGE_PATH;
  const queue = shadowIo ? autopilotWriteQueue : writeQueue;
  const pending = queue.then(async () => {
    try {
      const tmpPath = `${filePath}.${process.pid}.tmp`;
      await fs.writeFile(tmpPath, typeof content === 'function' ? content() : content);
      await fs.rename(tmpPath, filePath);
      afterWrite?.();
    } catch (error) {
      console.error(
        `[persist] write failed for ${filePath}:`,
        errorMessage(error)
      );
      if (strict) throw error;
    }
  });
  if (shadowIo)
    autopilotWriteQueue = pending.catch(() => {});
  else writeQueue = pending.catch(() => {});
  return pending;
}

function log(level, message, meta = {}) {
  const entry = {
    id: randomUUID(),
    ts: new Date().toISOString(),
    level,
    message,
    meta,
  };
  logs.unshift(entry);
  logs = logs.slice(0, MAX_LOGS);
  scheduleLogFlush();
  const line = `[${entry.ts}] ${level.toUpperCase()} ${message}`;
  if (level === 'error') console.error(line, meta);
  else console.log(line, meta);
}

function sendJson(res, status, data) {
  res.writeHead(status, { 'content-type': 'application/json; charset=utf-8' });
  res.end(JSON.stringify(data));
}

function slug(value) {
  return String(value || '')
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/(^-|-$)/g, '');
}

function errorMessage(error) {
  if (!(error instanceof Error)) return String(error);
  // undici's fetch() sets .message to a generic "fetch failed" and hides the
  // real reason (ECONNRESET/ETIMEDOUT/EAI_AGAIN/TLS...) in .cause. Surface it.
  const cause = error.cause?.code || error.cause?.message;
  return cause ? `${error.message} (${cause})` : error.message;
}

// Strip the admin token before a URL is logged so it never lands in logs.json.
function sanitizeUrl(rawUrl) {
  try {
    const url = new URL(rawUrl || '/', 'http://localhost');
    if (url.searchParams.has('token')) url.searchParams.set('token', '***');
    return url.pathname + url.search;
  } catch {
    return '/';
  }
}

function cloneData(value) {
  try {
    return structuredClone(value);
  } catch {
    return JSON.parse(JSON.stringify(value));
  }
}

function withTimeout(promise, ms, message) {
  let timer;
  const timeout = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(message)), ms);
    if (typeof timer.unref === 'function') timer.unref();
  });
  return Promise.race([promise, timeout]).finally(() => clearTimeout(timer));
}

function maxSlackTs(a, b) {
  return Number(a || 0) >= Number(b || 0) ? a : b;
}

// Run without credentials, timers or network: node src/server.mjs --self-test.
async function testGithubIssueReconcile() {
  const { default: test } = await import('node:test');
  const { default: assert } = await import('node:assert/strict');
  const stamp = '2026-09-01T00:00:00Z';
  const link = {
    id: 'link',
    issue_id: 'issue',
    repository: 'owner/repo',
    number: 1,
    github_state: 'open',
    github_updated_at: stamp,
    last_synced_vibe_updated_at: stamp,
    synced_title: 'title',
    synced_description: null,
    synced_vibe_status_id: '00000000-0000-0000-0000-000000000001',
    synced_milestone_id: null,
    synced_github_milestone_number: null,
    comments_synced_after: stamp,
  };
  const external = {
    title: 'title',
    body: '',
    state: 'open',
    updated_at: stamp,
  };
  const issue = {
    id: 'issue',
    title: 'title',
    description: null,
    status_id: '00000000-0000-0000-0000-000000000001',
    updated_at: stamp,
  };
  function harness() {
    const calls = [];
    const data = {
      githubComments: [],
      vibeComments: [],
      now: Date.now(),
      fail: null,
    };
    const row = { ...link };
    const ghIssue = { ...external, comments: 0 };
    const github = { id: 'github', config: { apiBase: 'https://github.test' } };
    const vibe = { id: 'vibe', config: {} };
    const stampNow = () => new Date(++data.now).toISOString();
    const context = vm.createContext({
      URLSearchParams,
      createHash,
      Map,
      Set,
      console,
      Date: class extends Date {
        static now() {
          return data.now;
        }
      },
      githubHeaders: () => ({}),
      syncGithubMilestone: async () => ({
        milestoneId: null,
        githubNumber: null,
      }),
      withoutGithubIssueMarker: () => null,
      shouldSyncGithubProjectStatus: () => false,
      reconcileGithubIssueParent: async () => undefined,
      normalizeOptionalTimestamp,
      planCommentSync,
      withCommentMarker,
      withoutCommentMarker,
      githubCommentSyncCache: new Map(),
      fetch: async (url, options = {}) => {
        const method = options.method || 'GET';
        calls.push([method, url, options.body]);
        if (data.fail === 'github') {
          data.fail = null;
          throw new Error('injected GitHub failure');
        }
        let body = ghIssue;
        if (url.includes('/comments?')) {
          const params = new URL(url).searchParams;
          const since = params.get('since');
          const page = Number(params.get('page'));
          body = data.githubComments
            .filter(
              (comment) =>
                !since || Date.parse(comment.updated_at) > Date.parse(since)
            )
            .slice((page - 1) * 100, page * 100);
        } else if (method === 'POST' && url.endsWith('/comments')) {
          body = {
            id: data.githubComments.length + 1,
            body: JSON.parse(options.body).body,
            updated_at: stampNow(),
            user: { login: 'bot' },
          };
          data.githubComments.push(body);
          ghIssue.comments = data.githubComments.length;
          ghIssue.updated_at = body.updated_at;
        } else if (method === 'PATCH' && url.includes('/issues/comments/')) {
          body = data.githubComments.find(
            (comment) => String(comment.id) === url.split('/').at(-1)
          );
          Object.assign(body, JSON.parse(options.body), {
            updated_at: stampNow(),
          });
          ghIssue.updated_at = body.updated_at;
        }
        const text = JSON.stringify(body);
        return { ok: true, text: async () => text };
      },
      vibeApi: async (_vibe, method, url, payload) => {
        calls.push([method, url, payload]);
        if (
          (data.fail === 'vibe' && url.includes('issue_comments')) ||
          (data.fail === 'mapping' &&
            method === 'PATCH' &&
            url.startsWith('/v1/issue_comments/'))
        ) {
          data.fail = null;
          throw new Error('injected Vibe failure');
        }
        if (url.startsWith('/v1/issue_comments?')) {
          const since = new URL(url, 'https://vibe.test').searchParams.get(
            'updated_after'
          );
          return {
            issue_comments: structuredClone(
              data.vibeComments.filter(
                (comment) =>
                  !since || Date.parse(comment.updated_at) >= Date.parse(since)
              )
            ),
          };
        }
        if (method === 'GET' && url.startsWith('/v1/github_issue_links?')) {
          return {
            comment_versions: [{ issue_id: row.issue_id, ...version() }],
          };
        }
        if (url === '/v1/issue_comments' && method === 'POST') {
          const comment = {
            ...payload,
            id: `v${data.vibeComments.length + 1}`,
            created_at: stampNow(),
            updated_at: stampNow(),
          };
          data.vibeComments.push(comment);
          return { data: structuredClone(comment) };
        }
        if (url.startsWith('/v1/issue_comments/') && method === 'PATCH') {
          const comment = data.vibeComments.find(
            (item) => item.id === url.split('/').at(-1)
          );
          Object.assign(comment, payload, { updated_at: stampNow() });
          return { data: structuredClone(comment) };
        }
        if (method === 'PATCH') Object.assign(row, payload);
        return { data: { ...row } };
      },
      log: async () => {},
    });
    const functions = [
      reconcileGithubIssueLink,
      reconcileGithubIssueComments,
      fetchGithubIssueComments,
      fetchGithubIssueSnapshot,
      vibeCommentSnapshotVersion,
      patchGithubIssueLink,
      githubLinkFieldEqual,
      githubCommentSyncKey,
      githubCreateIssueComment,
      githubUpdateIssueComment,
    ];
    vm.runInContext(functions.map((fn) => fn.toString()).join('\n'), context);
    const version = () => ({
      comment_count: data.vibeComments.length,
      version: vibeCommentSnapshotVersion(data.vibeComments),
    });
    const run = (override = version()) =>
      context.reconcileGithubIssueComments(
        github,
        vibe,
        row,
        { ...ghIssue },
        'https://github.test',
        override
      );
    const settle = async () => {
      await run();
      await run();
      calls.length = 0;
    };
    return {
      calls,
      context,
      data,
      row,
      ghIssue,
      github,
      vibe,
      version,
      run,
      settle,
    };
  }
  await test('unchanged link skips PATCH; real title changes pass', async () => {
    const { calls, context } = harness();
    const run = (row) =>
      context.reconcileGithubIssueLink(
        { config: { fields: { comments: false } } },
        { config: {} },
        { config: {} },
        { ...link },
        row,
        {}
      );
    await run({ ...issue });
    assert.equal(calls.filter(([method]) => method === 'PATCH').length, 0);
    await run({ ...issue, title: 'changed' });
    assert.ok(
      calls.some(
        ([method, url]) =>
          method === 'PATCH' && url.includes('github_issue_links')
      )
    );
  });
  await test('PATCH comparison preserves types, clears and timestamp precision', async () => {
    assert.ok(
      githubLinkFieldEqual(
        'github_updated_at',
        stamp,
        '2026-09-01T09:00:00.000+09:00'
      )
    );
    assert.ok(
      !githubLinkFieldEqual(
        'github_updated_at',
        '2026-09-01T00:00:00.000001Z',
        stamp
      )
    );
    assert.ok(!githubLinkFieldEqual('github_updated_at', 'invalid', 'invalid'));
    assert.ok(githubLinkFieldEqual('synced_github_milestone_number', 3, '3'));
    assert.ok(!githubLinkFieldEqual('synced_github_milestone_number', 3, ''));
    assert.ok(!githubLinkFieldEqual('synced_github_milestone_number', 3, 4));
    assert.ok(githubLinkFieldEqual('synced_title', 'keep', null));
    assert.ok(githubLinkFieldEqual('synced_description', 'keep', undefined));
    assert.ok(!githubLinkFieldEqual('synced_description', 'clear', null));
    assert.ok(!githubLinkFieldEqual('synced_description', undefined, null));
    assert.ok(!githubLinkFieldEqual('synced_title', '3', 3));
    assert.ok(!githubLinkFieldEqual('future_array', ['a', 'b'], ['b', 'a']));
    assert.ok(
      githubLinkFieldEqual(
        'synced_parent_issue_id',
        'ABCDEF00-0000-0000-0000-000000000001',
        'abcdef00-0000-0000-0000-000000000001'
      )
    );
  });
  await test('idle links skip PATCH and comment GETs after warmup', async () => {
    let patches = 0;
    let commentGets = 0;
    for (let index = 0; index < 123; index += 1) {
      const h = harness();
      await h.settle();
      for (let tick = 0; tick < 15; tick += 1) {
        await h.context.reconcileGithubIssueLink(
          { config: {} },
          h.github,
          h.vibe,
          h.row,
          { ...issue },
          { commentVersion: h.version() }
        );
      }
      patches += h.calls.filter(
        ([method, url]) =>
          method === 'PATCH' && url.includes('github_issue_links')
      ).length;
      commentGets += h.calls.filter(
        ([method, url]) =>
          (method === 'GET' && url.includes('/comments?')) ||
          (method === 'GET' && url.includes('/issue_comments?'))
      ).length;
    }
    assert.equal(patches, 0);
    assert.equal(commentGets, 0);
  });
  await test('poll forwards comment versions and prunes caches for removed rules', async () => {
    const h = harness();
    Object.assign(h.github.config, { owner: 'owner', repo: 'repo' });
    h.vibe.enabled = true;
    h.vibe.config.projectId = 'project';
    h.context.state = {
      rules: [
        {
          enabled: true,
          kind: 'github_issue_sync',
          config: {
            githubConnectorId: h.github.id,
            vibeConnectorId: h.vibe.id,
          },
        },
      ],
    };
    h.context.findConnector = () => h.vibe;
    h.context.retryPendingGithubIssueLinks = async () => 0;
    h.context.backfillGithubIssueMapLinks = async () => 0;
    h.context.loadGithubIssueNodes = async () => new Map();
    h.context.githubRepositoryMoves = githubRepositoryMoves;
    h.context.relocateGithubIssueLinks = async () => {};
    h.context.relocateGithubMilestones = async () => new Set();
    h.context.githubIssueLinkKey = githubIssueLinkKey;
    h.context.shouldReconcileGithubIssueLink = shouldReconcileGithubIssueLink;
    const api = h.context.vibeApi;
    h.context.vibeApi = async (connector, method, url, payload) => {
      if (url.includes('project_id=')) {
        h.calls.push([method, url]);
        if (url.includes('/github_issue_links?')) {
          return {
            github_issue_links: [{ ...h.row }],
            comment_versions: [{ issue_id: h.row.issue_id, ...h.version() }],
          };
        }
        if (url.startsWith('/v1/issues?')) return { issues: [{ ...issue }] };
        return {};
      }
      return api(connector, method, url, payload);
    };
    vm.runInContext(reconcileGithubIssueRules.toString(), h.context);
    await h.context.reconcileGithubIssueRules(h.github);
    await h.context.reconcileGithubIssueRules(h.github);
    h.calls.length = 0;
    await h.context.reconcileGithubIssueRules(h.github);
    assert.ok(
      h.calls.some(([, url]) => url.includes('include_comment_versions=true'))
    );
    assert.ok(
      !h.calls.some(
        ([, url]) =>
          url.includes('/issue_comments?') || url.includes('/comments?')
      )
    );
    h.context.state.rules = [];
    await h.context.reconcileGithubIssueRules(h.github);
    assert.equal(h.context.githubCommentSyncCache.size, 0);
  });
  await test('changed GitHub comments import incrementally; old counterparts prevent duplicates', async () => {
    const h = harness();
    h.data.githubComments.push({ id: 1, body: 'old', updated_at: stamp });
    h.data.vibeComments.push({
      id: 'v1',
      message: 'old',
      github_comment_id: '1',
      created_at: stamp,
      updated_at: stamp,
    });
    h.ghIssue.comments = 1;
    await h.settle();
    const before = h.data.now;
    h.data.now += 240_000;
    const changedAt = new Date(h.data.now).toISOString();
    h.data.githubComments[0] = { id: 1, body: 'edited', updated_at: changedAt };
    h.ghIssue.updated_at = changedAt;
    await h.run();
    assert.equal(h.data.vibeComments[0].message, 'edited');
    assert.equal(h.data.vibeComments.length, 1);
    const gets = h.calls.filter(
      ([method, url]) =>
        method === 'GET' &&
        (url.includes('/comments?') || url.includes('/issue_comments?'))
    );
    assert.equal(gets.length, 2);
    assert.ok(
      gets.every(
        ([, url]) => url.includes('since=') || url.includes('updated_after=')
      )
    );
    const cursor = new URL(gets[0][1]).searchParams.get('since');
    assert.ok(Date.parse(cursor) <= before - 60_000);
    assert.equal(h.row.comments_synced_after, stamp);
  });
  await test('Vibe-only edits and new comments sync without a GitHub issue timestamp change', async () => {
    const h = harness();
    h.data.githubComments.push({ id: 1, body: 'old', updated_at: stamp });
    h.data.vibeComments.push({
      id: 'v1',
      message: 'old',
      github_comment_id: '1',
      created_at: stamp,
      updated_at: stamp,
    });
    h.ghIssue.comments = 1;
    await h.settle();
    h.data.now += 240_000;
    h.data.vibeComments[0] = {
      ...h.data.vibeComments[0],
      message: 'native edit',
      updated_at: new Date(h.data.now).toISOString(),
    };
    const oldGithubStamp = h.ghIssue.updated_at;
    await h.run();
    assert.equal(
      withoutCommentMarker(h.data.githubComments[0].body),
      'native edit'
    );
    assert.ok(h.ghIssue.updated_at !== oldGithubStamp);
    h.row.github_updated_at = h.ghIssue.updated_at;
    await h.settle();
    const createdAt = new Date(h.data.now + 1).toISOString();
    h.data.vibeComments.push({
      id: 'v2',
      message: 'native new',
      created_at: createdAt,
      updated_at: createdAt,
    });
    await h.run();
    assert.equal(h.data.githubComments.length, 2);
    assert.equal(h.data.vibeComments[1].github_comment_id, '2');
  });
  await test('overlapping cursor confirms same-second edits without duplicate imports', async () => {
    const h = harness();
    h.data.githubComments.push({ id: 1, body: 'old', updated_at: stamp });
    h.data.vibeComments.push({
      id: 'v1',
      message: 'old',
      github_comment_id: '1',
      created_at: stamp,
      updated_at: stamp,
    });
    h.ghIssue.comments = 1;
    // The issue snapshot predates the edit but has the same second timestamp.
    h.ghIssue.updated_at = new Date(h.data.now).toISOString();
    h.row.github_updated_at = h.ghIssue.updated_at;
    await h.run();
    const boundary = new Date(h.data.now).toISOString();
    h.data.githubComments[0] = {
      id: 1,
      body: 'boundary edit',
      updated_at: boundary,
    };
    await h.run();
    assert.equal(h.data.vibeComments[0].message, 'boundary edit');
    await h.run();
    assert.equal(h.data.vibeComments.length, 1);
  });
  await test('missing/reset cursors, missing metadata and failures always retry a full read', async () => {
    const h = harness();
    await h.settle();
    h.context.githubCommentSyncCache.values().next().value.cursor = null;
    await h.run();
    assert.ok(
      h.calls
        .filter(([method]) => method === 'GET')
        .every(
          ([, url]) =>
            !url.includes('since=') && !url.includes('updated_after=')
        )
    );
    await h.settle();
    h.ghIssue.updated_at = new Date(h.data.now).toISOString();
    h.data.fail = 'github';
    await assert.rejects(h.run(), /injected/);
    assert.equal(h.context.githubCommentSyncCache.size, 0);
    // Metadata may already have been saved by the main reconcile before failure.
    h.row.github_updated_at = h.ghIssue.updated_at;
    h.calls.length = 0;
    await h.run();
    assert.ok(
      h.calls
        .filter(([method]) => method === 'GET')
        .every(
          ([, url]) =>
            !url.includes('since=') && !url.includes('updated_after=')
        )
    );
    await h.settle();
    await h.run(null);
    assert.equal(h.context.githubCommentSyncCache.size, 0);
  });
  await test('a failed mapping write retries full history and repairs without duplicate publication', async () => {
    const h = harness();
    await h.settle();
    const createdAt = new Date(h.data.now).toISOString();
    h.data.vibeComments.push({
      id: 'native',
      message: 'publish once',
      created_at: createdAt,
      updated_at: createdAt,
    });
    h.data.fail = 'mapping';
    await assert.rejects(h.run(), /injected/);
    assert.equal(h.data.githubComments.length, 1);
    assert.equal(h.context.githubCommentSyncCache.size, 0);
    await h.run();
    assert.equal(h.data.githubComments.length, 1);
    assert.equal(h.data.vibeComments[0].github_comment_id, '1');
  });
  await test('a deleted GitHub comment drops the cached counterpart on a full refresh', async () => {
    const h = harness();
    h.data.githubComments.push({ id: 1, body: 'old', updated_at: stamp });
    h.data.vibeComments.push({
      id: 'v1',
      message: 'old',
      github_comment_id: '1',
      created_at: stamp,
      updated_at: stamp,
    });
    h.ghIssue.comments = 1;
    await h.settle();
    h.data.githubComments = [];
    h.ghIssue.comments = 0;
    await h.run();
    const cached = h.context.githubCommentSyncCache.values().next().value;
    assert.equal(cached.githubComments.size, 0);
    assert.ok(
      h.calls
        .filter(([method]) => method === 'GET')
        .every(
          ([, url]) =>
            !url.includes('since=') && !url.includes('updated_after=')
        )
    );
  });
  await test('cache is scoped to connector configuration and immutable publication cutoff', async () => {
    const h = harness();
    await h.settle();
    h.vibe.config = { baseUrl: 'https://another-vibe.test' };
    await h.run();
    assert.ok(h.calls.some(([method]) => method === 'GET'));
    await h.settle();
    h.row.comments_synced_after = null;
    h.data.vibeComments.push({
      id: 'private',
      message: 'pre-existing private',
      created_at: stamp,
      updated_at: stamp,
    });
    await h.run();
    assert.equal(h.data.githubComments.length, 0);
    assert.ok(h.row.comments_synced_after);
  });
  await test('comment revision wire format preserves microseconds, timezone and row order', () => {
    const rows = [
      {
        id: '00000000-0000-0000-0000-00000000000A',
        updated_at: '2026-09-15T09:00:00.123456+09:00',
      },
      {
        id: '00000000-0000-0000-0000-000000000001',
        updated_at: '2026-09-14T23:59:59.000001Z',
      },
    ];
    const expected = 'v1:7a08436d059eb88a1eddd63a65610327';
    assert.equal(vibeCommentSnapshotVersion(rows), expected);
    assert.equal(vibeCommentSnapshotVersion(rows.toReversed()), expected);
    rows[1].updated_at = '2026-09-14T23:59:59.000002Z';
    assert.notEqual(vibeCommentSnapshotVersion(rows), expected);
    rows[1].updated_at = 'invalid';
    assert.equal(vibeCommentSnapshotVersion(rows), null);
    assert.equal(
      vibeCommentSnapshotVersion([]),
      'v1:d41d8cd98f00b204e9800998ecf8427e'
    );
  });
  await test('clock skew cannot hide new comments or edits outside the cursor', async () => {
    for (const editing of [false, true]) {
      const h = harness();
      if (editing) {
        h.data.githubComments.push({ id: 1, body: 'old', updated_at: stamp });
        h.data.vibeComments.push({
          id: 'v1',
          message: 'old',
          github_comment_id: '1',
          created_at: stamp,
          updated_at: stamp,
        });
        h.ghIssue.comments = 1;
      }
      await h.settle();
      const serverTime = new Date(h.data.now - 120_000).toISOString();
      if (editing) {
        Object.assign(h.data.vibeComments[0], {
          message: 'must sync',
          updated_at: serverTime,
        });
      } else {
        h.data.vibeComments.push({
          id: 'native',
          message: 'must sync',
          created_at: serverTime,
          updated_at: serverTime,
        });
      }
      await h.run();
      assert.equal(h.data.githubComments.length, 1);
      assert.equal(
        withoutCommentMarker(h.data.githubComments[0].body),
        'must sync'
      );
      assert.ok(
        h.calls.some(
          ([method, url]) =>
            method === 'GET' &&
            url.startsWith('/v1/issue_comments?') &&
            !url.includes('updated_after=')
        ),
        'an incomplete delta must retry without a cursor'
      );
    }
  });
  await test('a late commit older than the advanced cursor is recovered', async () => {
    const h = harness();
    await h.settle();
    const transactionTime = new Date(h.data.now).toISOString();
    h.data.now += 120_000;
    h.data.vibeComments.push({
      id: 'private',
      message: 'unrelated edit',
      created_at: stamp,
      updated_at: new Date(h.data.now).toISOString(),
    });
    await h.settle();
    h.data.vibeComments.push({
      id: 'late',
      message: 'late commit',
      created_at: transactionTime,
      updated_at: transactionTime,
    });
    await h.run();
    assert.equal(h.data.githubComments.length, 1);
    assert.equal(
      withoutCommentMarker(h.data.githubComments[0].body),
      'late commit'
    );
  });
  await test('deletion during pagination retries before importing incomplete history', async () => {
    const h = harness();
    h.data.githubComments = Array.from({ length: 201 }, (_, index) => ({
      id: index + 1,
      body: `comment ${index + 1}`,
      updated_at: stamp,
    }));
    h.ghIssue.comments = 201;
    const fetch = h.context.fetch;
    let deleted = false;
    h.context.fetch = async (url, options) => {
      const response = await fetch(url, options);
      if (
        !deleted &&
        url.includes('/comments?') &&
        new URL(url).searchParams.get('page') === '1'
      ) {
        deleted = true;
        h.data.githubComments.shift();
        h.ghIssue.comments = 200;
        h.ghIssue.updated_at = new Date(h.data.now).toISOString();
      }
      return response;
    };
    await h.run();
    assert.equal(h.data.vibeComments.length, 200);
    assert.ok(h.data.vibeComments.some((c) => c.github_comment_id === '101'));
    assert.ok(
      !h.data.vibeComments.some((c) => c.github_comment_id === '1'),
      'the discarded partial snapshot must not produce imports'
    );
    h.row.github_updated_at = h.ghIssue.updated_at;
    await h.settle();
    for (let tick = 0; tick < 15; tick += 1) await h.run();
    assert.ok(
      !h.calls.some(
        ([method, url]) =>
          method === 'GET' &&
          (url.includes('/comments?') || url.includes('/issue_comments?'))
      )
    );
  });
  await test('same-second delete and insert are recovered by a full confirmation', async () => {
    for (const incremental of [false, true]) {
      const h = harness();
      if (incremental) {
        await h.settle();
        h.data.now += 240_000;
      }
      h.data.githubComments = Array.from({ length: 201 }, (_, index) => ({
        id: index + 1,
        body: `comment ${index + 1}`,
        updated_at: incremental
          ? new Date(h.data.now - 120_000).toISOString()
          : stamp,
      }));
      h.ghIssue.comments = 201;
      h.ghIssue.updated_at = new Date(h.data.now).toISOString();
      h.row.github_updated_at = h.ghIssue.updated_at;
      const fetch = h.context.fetch;
      let replaced = false;
      h.context.fetch = async (url, options) => {
        const response = await fetch(url, options);
        if (
          !replaced &&
          url.includes('/comments?') &&
          new URL(url).searchParams.get('page') === '1'
        ) {
          replaced = true;
          h.data.githubComments.shift();
          h.data.githubComments.push({
            id: 202,
            body: 'replacement',
            updated_at: h.ghIssue.updated_at,
          });
        }
        return response;
      };
      await h.run();
      await h.run();
      assert.ok(h.data.vibeComments.some((c) => c.github_comment_id === '101'));
      await h.settle();
      for (let tick = 0; tick < 15; tick += 1) await h.run();
      assert.ok(
        !h.calls.some(
          ([method, url]) =>
            method === 'GET' &&
            (url.includes('/comments?') || url.includes('/issue_comments?'))
        )
      );
    }
  });
  await test('repeated inconsistent reads have a bounded retry and no comment writes or checkpoint', async () => {
    const h = harness();
    const fetch = h.context.fetch;
    h.context.fetch = async (url, options) => {
      const response = await fetch(url, options);
      if (url.includes('/comments?')) {
        h.ghIssue.updated_at = new Date(++h.data.now).toISOString();
      }
      return response;
    };
    await assert.rejects(h.run(), /snapshot changed or is incomplete/);
    assert.equal(
      h.calls.filter(([, url]) => url.includes('/comments?')).length,
      2
    );
    assert.equal(h.context.githubCommentSyncCache.size, 0);
    assert.ok(h.calls.every(([method]) => method === 'GET'));
    h.context.fetch = fetch;
    await h.run();
    assert.equal(h.context.githubCommentSyncCache.size, 1);
  });
  await test('GitHub cursors use source time even when the worker clock is ahead', async () => {
    const h = harness();
    h.data.githubComments.push({ id: 1, body: 'old', updated_at: stamp });
    h.data.vibeComments.push({
      id: 'v1',
      message: 'old',
      github_comment_id: '1',
      created_at: stamp,
      updated_at: stamp,
    });
    h.ghIssue.comments = 1;
    await h.settle();
    const sourceTime = new Date(h.data.now - 120_000).toISOString();
    h.data.githubComments[0] = {
      id: 1,
      body: 'source edit',
      updated_at: sourceTime,
    };
    h.ghIssue.updated_at = sourceTime;
    await h.run();
    assert.equal(h.data.vibeComments[0].message, 'source edit');
    const get = h.calls.find(([, url]) => url.includes('/comments?'));
    assert.equal(
      new URL(get[1]).searchParams.get('since'),
      '2026-08-31T23:59:00.000Z'
    );
  });
  await test('legacy comment revisions keep the full-sync compatibility path', async () => {
    const h = harness();
    await h.run({ comment_count: 0, version: 'legacy-opaque-revision' });
    assert.equal(h.context.githubCommentSyncCache.size, 0);
    assert.ok(
      h.calls
        .filter(([method]) => method === 'GET')
        .every(
          ([, url]) =>
            !url.includes('since=') && !url.includes('updated_after=')
        )
    );
  });
  await test('pagination reads complete histories at and beyond 2000 comments', async () => {
    for (const count of [1999, 2000, 2001]) {
      const h = harness();
      h.data.githubComments = Array.from({ length: count }, (_, id) => ({
        id,
        body: 'comment',
        updated_at: stamp,
      }));
      const rows = await h.context.fetchGithubIssueComments(
        'https://github.test',
        'owner/repo',
        1,
        ''
      );
      assert.equal(rows.length, count);
      assert.equal(h.calls.length, Math.floor(count / 100) + 1);
    }
  });
  await test('a 409 link conflict is not queued and backfill adopts the existing link', async () => {
    // 같은 GitHub 이슈가 다른 Vibe 이슈에 이미 연결돼 있으면 POST 는 영원히 409 다.
    const rule = {
      id: 'sync',
      kind: 'github_issue_sync',
      enabled: true,
      config: { githubConnectorId: 'github', vibeConnectorId: 'vibe' },
    };
    const github = {
      id: 'github',
      type: 'github',
      enabled: true,
      config: { token: 'token', owner: 'owner', repo: 'repo' },
    };
    const vibe = {
      id: 'vibe',
      type: 'vibe_kanban',
      enabled: true,
      config: { projectId: 'project', issueMap: { 'owner/repo#5': 'copy' } },
    };
    const copy = { id: 'copy', project_id: 'project', title: 'copy #5' };
    const logs = [];
    const linkCalls = [];
    const context = vm.createContext({
      state: { githubIssueLinkOperations: [] },
      findRule: () => rule,
      findConnector: (id) => (id === 'vibe' ? vibe : github),
      vibeApi: async (_connector, method, url) => {
        if (method === 'GET') return { ...copy };
        throw Object.assign(new Error(`Vibe POST ${url} failed: 409`), {
          status: 409,
        });
      },
      findGithubIssueLinkForIssue: async () => null,
      fetchGithubIssueByUrl: async () => ({
        number: 5,
        html_url: 'https://github.com/owner/repo/issues/5',
        state: 'open',
      }),
      persistState: async () => {},
      log: async (level, message) => logs.push([level, message]),
      linkGithubIssue: async (input) => linkCalls.push(input),
      cloneData: structuredClone,
      assertGithubIssueProject,
      ensureGithubIssueForLink,
      shouldSyncGithubProjectStatus: () => false,
      normalizeOptionalTimestamp,
      adoptLinkedGithubIssueMapEntries,
      githubIssueMapBackfillEntries,
      backfillLegacyGithubIssueLinks,
      errorMessage,
    });
    vm.runInContext(
      [
        linkGithubIssueOnce,
        removeGithubIssueLinkOperation,
        backfillGithubIssueMapLinks,
      ]
        .map((fn) => fn.toString())
        .join('\n'),
      context
    );

    await assert.rejects(
      context.linkGithubIssueOnce(
        {
          ruleId: 'sync',
          mode: 'existing',
          url: 'https://github.com/owner/repo/issues/5',
          issueId: 'copy',
          title: 'copy #5',
        },
        'sync:copy'
      ),
      (error) => error.alreadyLinked === true
    );
    assert.equal(context.state.githubIssueLinkOperations.length, 0);

    await context.backfillGithubIssueMapLinks({
      rule,
      github,
      vibe,
      issues: new Map([['copy', copy]]),
      links: [{ repository: 'owner/repo', number: 5, issue_id: 'original' }],
    });
    assert.equal(vibe.config.issueMap['owner/repo#5'], 'original');
    assert.equal(linkCalls.length, 0);
    assert.ok(logs.every(([level]) => level === 'info'));
  });
  await test('poll does not copy a GitHub issue already linked from Vibe', async () => {
    // Vibe 에서 create 모드로 만든 GitHub 이슈는 seen 에 없어서, 담당자가
    // 지정되면 poll 후보로 들어온다. 프로젝트 링크로 걸러 사본을 막는다.
    const rule = {
      id: 'sync',
      kind: 'github_issue_sync',
      enabled: true,
      config: { githubConnectorId: 'github', vibeConnectorId: 'vibe' },
    };
    const github = {
      id: 'github',
      type: 'github',
      enabled: true,
      config: { token: 'token', owner: 'Owner', repo: 'repo' },
    };
    const vibe = {
      id: 'vibe',
      type: 'vibe_kanban',
      enabled: true,
      config: {
        baseUrl: 'https://vibe.test',
        projectId: 'project',
        statusId: 'todo',
        issueMap: {},
      },
    };
    const links = [];
    const created = [];
    const context = vm.createContext({
      state: { githubIssueLinkOperations: [] },
      findRule: () => rule,
      findConnector: (id) => (id === 'vibe' ? vibe : github),
      vibeApi: async (_connector, method, url, payload) => {
        if (method === 'GET' && url.startsWith('/v1/issues/')) {
          return { id: 'original', project_id: 'project', updated_at: stamp };
        }
        if (
          method === 'GET' &&
          url.includes('github_issue_links?project_id=project')
        ) {
          return { github_issue_links: links.map((link) => ({ ...link })) };
        }
        if (method === 'POST' && url === '/v1/github_issue_links') {
          links.push(payload);
          return { data: payload };
        }
        throw new Error(`unexpected ${method} ${url}`);
      },
      findGithubIssueLinkForIssue: async () => null,
      findGithubIssueByMarker: async () => null,
      createGithubIssue: async () => ({
        number: 7,
        html_url: 'https://github.com/Owner/repo/issues/7',
        node_id: 'node7',
        state: 'open',
        updated_at: stamp,
      }),
      syncGithubMilestone: async () => ({
        milestoneId: null,
        githubNumber: null,
      }),
      patchGithubIssueLink: async () => {},
      postVibeIssue: async (_connector, payload) => {
        created.push(payload);
        return { data: { id: `new-${created.length}` } };
      },
      linkGithubIssue: async () => {},
      persistState: async () => {},
      log: async () => {},
      cloneData: structuredClone,
      assertGithubIssueProject,
      ensureGithubIssueForLink,
      shouldSyncGithubProjectStatus: () => false,
      normalizeOptionalTimestamp,
      githubIssueLinkKey,
      githubIssueSyncVibeConnectorId,
    });
    vm.runInContext(
      [linkGithubIssueOnce, removeGithubIssueLinkOperation, createVibeIssue]
        .map((fn) => fn.toString())
        .join('\n'),
      context
    );

    await context.linkGithubIssueOnce(
      {
        ruleId: 'sync',
        mode: 'create',
        issueId: 'original',
        title: 'original',
      },
      'sync:original'
    );
    const pollEvent = (number) => ({
      source: 'github',
      type: 'issue',
      connectorId: 'github',
      repo: 'owner/repo',
      number,
      title: `#${number}`,
      url: `https://github.com/owner/repo/issues/${number}`,
    });
    const result = await context.createVibeIssue(
      'vibe',
      { title: '#7', sourceKey: 'owner/repo#7' },
      pollEvent(7),
      rule
    );
    assert.equal(result, null);
    assert.equal(created.length, 0);
    assert.equal(vibe.config.issueMap['owner/repo#7'], 'original');

    // 링크되지 않은 이슈는 그대로 가져온다.
    await context.createVibeIssue(
      'vibe',
      { title: '#8', sourceKey: 'owner/repo#8' },
      pollEvent(8),
      rule
    );
    assert.equal(created.length, 1);
    assert.equal(vibe.config.issueMap['owner/repo#8'], 'new-1');
  });
}
