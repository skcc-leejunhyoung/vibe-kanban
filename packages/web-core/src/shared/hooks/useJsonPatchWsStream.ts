import { useCallback, useEffect, useState, useRef } from 'react';
import { produce } from 'immer';
import type { Operation } from 'rfc6902';
import {
  applyUpsertPatch,
  applyUpsertPatchBatch,
} from '@/shared/lib/jsonPatch';
import { streamTiming } from '@/shared/lib/streamTiming';
import {
  isPersistentWorkspaceStream,
  isWorkspaceDraftStream,
} from '@/shared/lib/sseStream';
import { openLocalApiStream } from '@/shared/lib/localApiTransport';
import { useHostId } from '@/shared/providers/HostIdProvider';
import {
  getWsSnapshot,
  saveWsSnapshot,
  wsSnapshotKey,
} from '@/shared/lib/wsSnapshotCache';
import { WsConnectionHealth } from '@/shared/lib/wsConnectionHealth';
import {
  shouldReconnectForStreamSilence,
  shouldResetRunningStreamWatchdog,
} from '@/shared/lib/wsStreamHeartbeat';
import {
  shouldReconnectOnResume,
  FREEZE_SUSPECT_MS,
  RESUME_CONNECT_TIMEOUT_MS,
} from '@/shared/lib/wsStreamResume';

type WsJsonPatchMsg = { JsonPatch: Operation[] };
type WsReadyMsg = { Ready: true };
type WsFinishedMsg = { finished: boolean };
type WsHeartbeatMsg = { heartbeat: boolean };
type WsMsg = WsJsonPatchMsg | WsReadyMsg | WsFinishedMsg | WsHeartbeatMsg;

// Abandon a socket stuck in CONNECTING after this long and reconnect. WebKit
// standalone PWAs that are suspended/resumed can leave a WebSocket that never
// fires open/error/close; without this the loading spinner is indefinite.
const CONNECT_TIMEOUT_MS = 10_000;

// WebSocket has no handshake abort. Once a native upgrade is in flight,
// closing during CONNECTING produces a protocol failure in WebKit. Retire the
// subscription immediately and close the transport as soon as it can exchange
// close frames. The same connect deadline bounds an unresponsive peer.
function retireStreamSocket(socket: WebSocket) {
  if (
    socket.readyState !== WebSocket.CONNECTING ||
    !/^wss?:/.test(socket.url)
  ) {
    socket.close(1000);
    return;
  }
  const close = () => {
    clearTimeout(deadline);
    socket.onopen = null;
    socket.onclose = null;
    socket.close(1000);
  };
  const deadline = setTimeout(close, CONNECT_TIMEOUT_MS);
  socket.onopen = close;
  socket.onclose = () => {
    clearTimeout(deadline);
    socket.onopen = null;
    socket.onclose = null;
  };
}

// rAF may stop after a tab becomes hidden, including an already queued frame.
const PATCH_FLUSH_TIMEOUT_MS = 100;

interface UseJsonPatchStreamOptions<T> {
  /**
   * Called once when the stream starts to inject initial data
   */
  injectInitialEntry?: (data: T) => void;
  /**
   * Filter/deduplicate patches before applying them
   */
  deduplicatePatches?: (patches: Operation[]) => Operation[];
  /**
   * Keep the last materialized state per endpoint in a module-level cache and
   * serve it immediately when the same endpoint is consumed again (endpoint
   * switch back, reconnect). The server's snapshot replay then refreshes it —
   * stale-while-revalidate instead of blanking to `undefined`.
   */
  keepSnapshotForEndpoint?: boolean;
  /** Executor discovery sends a protocol Close after its terminal message. */
  serverClosesOnFinished?: boolean;
  /** Show the initial connection failure while automatic retries continue. */
  reportInitialFailure?: boolean;
  /** Route the stream to this host explicitly instead of inheriting page context. */
  targetHostId?: string | null;
  /** Reconcile a running snapshot when no authoritative state update arrives. */
  silenceTimeoutMs?: number;
  /** Whether the current snapshot still needs terminal-state reconciliation. */
  shouldReconcileAfterSilence?: (data: T) => boolean;
  /** Track control state in every applied batch, including cleanup cache flushes. */
  patchObserver?: {
    /** Pure scalar selection; the draft must not escape this call. */
    selectState: (data: T) => boolean;
    onApplied: (
      states: readonly boolean[],
      previous: T,
      current: T,
      isReady: boolean
    ) => void;
  };
}

interface UseJsonPatchStreamResult<T> {
  data: T | undefined;
  isConnected: boolean;
  isInitialized: boolean;
  error: string | null;
  /** Reconnect and replay the authoritative server snapshot. */
  reconcile: () => void;
  /** Apply queued messages before making a time-sensitive control decision. */
  flush: () => void;
}

/**
 * Generic hook for consuming WebSocket streams that send JSON messages with patches
 */
export const useJsonPatchWsStream = <T extends object>(
  endpoint: string | undefined,
  enabled: boolean,
  initialData: () => T,
  options?: UseJsonPatchStreamOptions<T>
): UseJsonPatchStreamResult<T> => {
  const [data, setData] = useState<T | undefined>(undefined);
  const [isConnected, setIsConnected] = useState(false);
  const [isInitialized, setIsInitialized] = useState(false);
  const initializedForEndpointRef = useRef<string | undefined>(undefined);
  const [error, setError] = useState<string | null>(null);
  const wsRef = useRef<WebSocket | null>(null);
  const dataRef = useRef<T | undefined>(undefined);
  const initialDataRef = useRef(initialData);
  // Initializers describe the next subscription; their identity isn't a
  // subscription key. Endpoint, enabled and host changes still reconnect.
  initialDataRef.current = initialData;
  const patchObserver = options?.patchObserver;
  const patchObserverRef = useRef(patchObserver);
  useEffect(() => {
    patchObserverRef.current = patchObserver;
  }, [patchObserver]);
  const flushRef = useRef<(() => void) | null>(null);
  const flush = useCallback(() => flushRef.current?.(), []);
  // Which endpoint the current `data` state belongs to. On an endpoint switch
  // there is one paint before the effect resets state; this lets the render
  // below serve the new endpoint's cached snapshot instead of the stale data.
  const dataEndpointRef = useRef<string | undefined>(undefined);
  // Whether `dataRef` holds real streamed/cached content (vs the empty
  // `initialData()` shell). Only real content is worth snapshotting.
  const dataPatchedRef = useRef<boolean>(false);
  // A cached snapshot (or an older successful connection to this endpoint)
  // must not count as proof that the current connection generation is live.
  const connectionHealthRef = useRef(new WsConnectionHealth());
  const healthEndpointRef = useRef<string | undefined>(undefined);
  const retryTimerRef = useRef<number | null>(null);
  const [retryNonce, setRetryNonce] = useState(0);
  const finishedRef = useRef<boolean>(false);
  const connectWatchdogRef = useRef<number | null>(null);
  const silenceWatchdogRef = useRef<number | null>(null);
  // Timestamp (ms) the document last became hidden, used by the resume handler
  // to tell a brief tab switch apart from a (possibly freezing) long background.
  const hiddenSinceRef = useRef<number | null>(null);
  // Set when the next connection is a resume reconnect, so the connect watchdog
  // uses the shorter resume timeout instead of the cold-connect timeout.
  const resumeReconnectRef = useRef<boolean>(false);
  // Mirrors of the connection state, read by the resume handler without making
  // it a dependency (which would re-bind listeners on every status change).
  const isConnectedRef = useRef<boolean>(false);
  const isInitializedRef = useRef<boolean>(false);

  const injectInitialEntry = options?.injectInitialEntry;
  const deduplicatePatches = options?.deduplicatePatches;
  const keepSnapshotForEndpoint = options?.keepSnapshotForEndpoint ?? false;
  // Default to the React-context host, not the transport's document-level
  // fallback: a split pane showing another host's workspace overrides the
  // context, while the document fallback would route this stream to whichever
  // host the focused route happens to be on.
  const contextHostId = useHostId();
  const targetHostId =
    options?.targetHostId !== undefined ? options.targetHostId : contextHostId;
  const streamKey = wsSnapshotKey(endpoint, targetHostId);
  const serverClosesOnFinished = options?.serverClosesOnFinished ?? false;
  const reportInitialFailure = options?.reportInitialFailure ?? false;
  const silenceTimeoutMs = options?.silenceTimeoutMs;
  const shouldReconcileAfterSilence = options?.shouldReconcileAfterSilence;

  const reconcile = useCallback(() => {
    if (!enabled || !endpoint) return;
    if (retryTimerRef.current) {
      window.clearTimeout(retryTimerRef.current);
      retryTimerRef.current = null;
    }
    setIsInitialized(false);
    setError(null);
    setRetryNonce((n) => n + 1);
  }, [enabled, endpoint]);

  useEffect(() => {
    isConnectedRef.current = isConnected;
  }, [isConnected]);
  useEffect(() => {
    isInitializedRef.current = isInitialized;
  }, [isInitialized]);

  function clearConnectWatchdog() {
    if (connectWatchdogRef.current) {
      window.clearTimeout(connectWatchdogRef.current);
      connectWatchdogRef.current = null;
    }
  }

  function clearSilenceWatchdog() {
    if (silenceWatchdogRef.current) {
      window.clearTimeout(silenceWatchdogRef.current);
      silenceWatchdogRef.current = null;
    }
  }

  function scheduleReconnect() {
    if (retryTimerRef.current) return; // already scheduled
    // Exponential backoff with cap: 1s, 2s, 4s, 8s (max), then stay at 8s
    const attempt = connectionHealthRef.current.failureCount();
    const delay = Math.min(8000, 1000 * Math.pow(2, attempt));
    retryTimerRef.current = window.setTimeout(() => {
      retryTimerRef.current = null;
      setRetryNonce((n) => n + 1);
    }, delay);
  }

  useEffect(() => {
    if (!enabled || !endpoint || !streamKey) {
      // Close connection and reset state
      if (wsRef.current) {
        wsRef.current.close();
        wsRef.current = null;
      }
      clearConnectWatchdog();
      clearSilenceWatchdog();
      if (retryTimerRef.current) {
        window.clearTimeout(retryTimerRef.current);
        retryTimerRef.current = null;
      }
      connectionHealthRef.current.reset();
      healthEndpointRef.current = undefined;
      finishedRef.current = false;
      setData(undefined);
      setIsConnected(false);
      setIsInitialized(false);
      setError(null);
      dataRef.current = undefined;
      return;
    }

    // Initialize data, preferring the endpoint's cached snapshot so returning
    // consumers paint immediately while the server replay refreshes it.
    if (!dataRef.current) {
      const cached = keepSnapshotForEndpoint
        ? getWsSnapshot<T>(streamKey)
        : undefined;
      if (cached) {
        dataRef.current = cached;
        dataPatchedRef.current = true;
        setData(cached);
      } else {
        dataRef.current = initialDataRef.current();
        dataPatchedRef.current = false;

        // Inject initial entry if provided
        if (injectInitialEntry) {
          injectInitialEntry(dataRef.current);
        }
      }
      dataEndpointRef.current = streamKey;
    }

    const controller = new AbortController();
    const { signal } = controller;
    let flushPending: ((publish?: boolean) => boolean) | undefined;
    if (healthEndpointRef.current !== streamKey) {
      healthEndpointRef.current = streamKey;
      setError(null);
    }
    const connectionGeneration =
      connectionHealthRef.current.startConnection(streamKey);

    const persistent = isPersistentWorkspaceStream(endpoint);
    let isReady = false;
    const recordConnectionFailure = () => {
      if (
        connectionHealthRef.current.recordFailure(connectionGeneration) ||
        (reportInitialFailure && !isReady)
      ) {
        setError('Connection failed');
      }
      scheduleReconnect();
    };

    // Create WebSocket if it doesn't exist
    if (!wsRef.current) {
      // Reset finished flag for new connection
      finishedRef.current = false;

      void (async () => {
        try {
          // StrictMode can retire the subscription in the same turn.
          await Promise.resolve();
          signal.throwIfAborted();
          const started = performance.now();
          const route = isWorkspaceDraftStream(endpoint)
            ? 'workspace-draft'
            : serverClosesOnFinished
              ? 'executor-options'
              : 'stream';
          const ws = await openLocalApiStream(
            endpoint,
            targetHostId !== undefined
              ? {
                  signal,
                  hostScope: 'explicit',
                  hostId: targetHostId,
                  relayHostId: targetHostId,
                }
              : { signal }
          );

          if (signal.aborted) {
            retireStreamSocket(ws);
            return;
          }

          streamTiming(route, 'created', started);
          let receivedSnapshot = false;
          const resetSilenceWatchdog = (receivedHeartbeat: boolean) => {
            const current = dataRef.current;
            const hasRunningProcess =
              !!current && !!shouldReconcileAfterSilence?.(current);
            if (!silenceTimeoutMs || !hasRunningProcess) {
              clearSilenceWatchdog();
              return;
            }
            if (
              !shouldResetRunningStreamWatchdog({
                hasRunningProcess,
                receivedHeartbeat,
              })
            ) {
              // The existing reconciliation deadline remains active. A
              // heartbeat cannot prove the preceding terminal state patch was
              // delivered, so it must not postpone this snapshot refresh.
              return;
            }
            clearSilenceWatchdog();
            silenceWatchdogRef.current = window.setTimeout(() => {
              silenceWatchdogRef.current = null;
              // A patch received just before the deadline may still be queued.
              // Applying it resets/clears this watchdog just as immediate
              // per-message application did before frame batching.
              if (flushPending?.()) return;
              if (
                !shouldReconnectForStreamSilence({
                  enabled,
                  hasEndpoint: !!endpoint,
                  finished: finishedRef.current,
                  isCurrentSocket: wsRef.current === ws,
                  readyState: ws.readyState,
                })
              ) {
                return;
              }

              // A WebSocket can remain OPEN after its receive path wedges.
              // Detach handlers before closing so its late close event cannot
              // race the reconnect scheduled below.
              ws.onopen = null;
              ws.onmessage = null;
              ws.onerror = null;
              ws.onclose = null;
              try {
                ws.close();
              } catch {
                /* ignore */
              }
              wsRef.current = null;
              setIsConnected(false);
              recordConnectionFailure();
            }, silenceTimeoutMs);
          };

          let pendingMessages: Operation[][] = [];
          let messageSequence = 0;
          let pendingSequence = 0;
          let rafId: number | null = null;
          let flushTimer: number | null = null;
          flushPending = (publish = true) => {
            if (rafId !== null) cancelAnimationFrame(rafId);
            if (flushTimer !== null) window.clearTimeout(flushTimer);
            rafId = flushTimer = null;
            const messages = pendingMessages;
            pendingMessages = [];
            const current = dataRef.current;
            if (!messages.length || !current) return false;

            let next = current;
            let updateError: string | null = null;
            let applied = false;
            const observer = patchObserverRef.current;
            let states: boolean[] = [];
            try {
              const batch = applyUpsertPatchBatch(
                current,
                messages,
                observer?.selectState
              );
              next = batch.data;
              states = batch.states;
              applied = true;
            } catch {
              // Preserve the old per-message rollback boundary if malformed
              // operations throw: valid neighboring messages must survive.
              for (const ops of messages) {
                try {
                  next = produce(next, (draft) => applyUpsertPatch(draft, ops));
                  if (observer) states.push(observer.selectState(next));
                  applied = true;
                  updateError = null;
                } catch (err) {
                  console.error('Failed to process WebSocket message:', err);
                  updateError = 'Failed to process stream update';
                }
              }
            }
            dataRef.current = next;
            if (applied) dataPatchedRef.current = true;
            if (publish) {
              if (applied) {
                setData(next);
                resetSilenceWatchdog(false);
              }
              // Later messages (even empty patches or heartbeats) clear an
              // earlier error. A delayed batch must preserve that ordering.
              if (pendingSequence === messageSequence) setError(updateError);
            }
            // Cleanup batches also advance control state (e.g. terminal timers)
            // without publishing React state. The owner cleans up on scope exit.
            if (applied) observer?.onApplied(states, current, next, isReady);
            return applied;
          };
          flushRef.current = () => {
            flushPending?.();
          };

          ws.onopen = () => {
            streamTiming(route, 'open', started);
            clearConnectWatchdog();
            // Back to a normal connection: subsequent reconnects (if any) use
            // the cold-connect watchdog again until the next resume.
            resumeReconnectRef.current = false;
            setIsConnected(true);
            // A cached snapshot can already contain a running process before
            // the fresh stream replay arrives.
            resetSilenceWatchdog(false);
            if (retryTimerRef.current) {
              window.clearTimeout(retryTimerRef.current);
              retryTimerRef.current = null;
            }
          };

          ws.onmessage = (event) => {
            try {
              const msg: WsMsg = JSON.parse(event.data);
              messageSequence++;
              connectionHealthRef.current.markLive(connectionGeneration);
              setError(null);

              if ('heartbeat' in msg) {
                flushPending?.();
                // Keep the transport health record live, but do not extend the
                // reconciliation deadline: a terminal JsonPatch can be lost
                // while heartbeats still arrive.
                resetSilenceWatchdog(true);
                return;
              }

              // Handle JsonPatch messages (same as SSE json_patch event)
              if ('JsonPatch' in msg) {
                if (!receivedSnapshot) {
                  receivedSnapshot = true;
                  streamTiming(route, 'first-snapshot', started);
                }
                const patches: Operation[] = msg.JsonPatch;
                const filtered = deduplicatePatches
                  ? deduplicatePatches(patches)
                  : patches;

                if (!filtered.length || !dataRef.current) return;
                pendingMessages.push(filtered);
                pendingSequence = messageSequence;
                if (flushTimer === null) {
                  if (document.visibilityState !== 'hidden') {
                    rafId = requestAnimationFrame(() => flushPending?.());
                  }
                  flushTimer = window.setTimeout(
                    () => flushPending?.(),
                    PATCH_FLUSH_TIMEOUT_MS
                  );
                }
              }

              // Handle Ready messages (initial data has been sent)
              if ('Ready' in msg) {
                flushPending?.();
                isReady = true;
                initializedForEndpointRef.current = streamKey;
                setIsInitialized(true);
                setError(null);
                resetSilenceWatchdog(false);
              }

              // Handle finished messages ({finished: true})
              // Treat finished as terminal - do NOT reconnect
              if ('finished' in msg && msg.finished) {
                // Older hosts can send only Finished when discovery fails to start.
                if (serverClosesOnFinished && !isReady) return;
                flushPending?.();
                finishedRef.current = true;
                clearConnectWatchdog();
                clearSilenceWatchdog();
                if (!serverClosesOnFinished) {
                  ws.close(1000, 'finished');
                  wsRef.current = null;
                }
                setIsConnected(false);
              }
            } catch (err) {
              flushPending?.();
              console.error('Failed to process WebSocket message:', err);
              setError('Failed to process stream update');
            }
          };

          ws.onerror = () => {
            // Don't set error here — onclose always fires after onerror
            // and handles retry logic. Setting error eagerly hides data
            // that was already received.
          };

          ws.onclose = (evt) => {
            flushPending?.();
            clearConnectWatchdog();
            clearSilenceWatchdog();
            setIsConnected(false);
            wsRef.current = null;

            if (signal.aborted || finishedRef.current) return;
            if (
              !persistent &&
              !serverClosesOnFinished &&
              evt?.code === 1000 &&
              evt.wasClean
            )
              return;
            recordConnectionFailure();
          };

          wsRef.current = ws;

          // Connect watchdog: if the socket never reaches OPEN, abandon it and
          // reconnect instead of waiting on the browser's multi-minute timeout.
          // A resume reconnect (freeze recovery) uses a shorter timeout since
          // its socket tends to zombie again and the user is already waiting.
          clearConnectWatchdog();
          const connectTimeoutMs = resumeReconnectRef.current
            ? RESUME_CONNECT_TIMEOUT_MS
            : CONNECT_TIMEOUT_MS;
          connectWatchdogRef.current = window.setTimeout(() => {
            connectWatchdogRef.current = null;
            if (signal.aborted || finishedRef.current) return;
            if (ws.readyState === WebSocket.OPEN) return;

            // Detach handlers so the zombie socket can't fire later, then drop
            // and reconnect through the normal backoff path.
            ws.onopen = null;
            ws.onmessage = null;
            ws.onerror = null;
            ws.onclose = null;
            try {
              ws.close();
            } catch {
              /* ignore */
            }
            if (wsRef.current === ws) {
              wsRef.current = null;
            }
            setIsConnected(false);
            recordConnectionFailure();
          }, connectTimeoutMs);
        } catch {
          if (signal.aborted) {
            return;
          }

          console.error('Failed to open WebSocket stream');
          recordConnectionFailure();
        }
      })();
    }

    return () => {
      controller.abort();
      flushRef.current = null;
      // Materialize the old endpoint's final batch for its cache without
      // publishing into an unmounted or newly scoped consumer.
      flushPending?.(false);
      clearConnectWatchdog();
      clearSilenceWatchdog();
      // Preserve the materialized state for this endpoint (closure-captured,
      // so an endpoint switch stores it under the OLD endpoint) before the
      // reset below discards it.
      if (
        keepSnapshotForEndpoint &&
        dataRef.current &&
        dataPatchedRef.current
      ) {
        saveWsSnapshot(streamKey, dataRef.current);
      }
      if (wsRef.current) {
        const ws = wsRef.current;

        // Clear all event handlers first to prevent callbacks after cleanup
        ws.onopen = null;
        ws.onmessage = null;
        ws.onerror = null;
        ws.onclose = null;

        retireStreamSocket(ws);
        wsRef.current = null;
      }
      if (retryTimerRef.current) {
        window.clearTimeout(retryTimerRef.current);
        retryTimerRef.current = null;
      }
      finishedRef.current = false;
      dataRef.current = undefined;
      setData(undefined);
      setIsConnected(false);
      setIsInitialized(false);
    };
  }, [
    endpoint,
    enabled,
    injectInitialEntry,
    deduplicatePatches,
    keepSnapshotForEndpoint,
    targetHostId,
    silenceTimeoutMs,
    shouldReconcileAfterSilence,
    serverClosesOnFinished,
    reportInitialFailure,
    retryNonce,
  ]);

  // When a suspended PWA is resumed (tab visible again / back online), a
  // not-yet-connected stream may be sitting on a dead socket whose close event
  // never fired. Force an immediate reconnect so the conversation loads without
  // the user having to switch workspaces or refresh.
  useEffect(() => {
    if (!enabled || !endpoint) return;
    if (typeof document === 'undefined') return;

    const onResume = (evt?: Event) => {
      // Record when we go hidden so the resume decision can measure how long we
      // were backgrounded (a long hide may mean the OS froze us).
      if (evt?.type === 'visibilitychange') {
        if (document.visibilityState === 'hidden') {
          hiddenSinceRef.current = Date.now();
          return;
        }
      }

      const hiddenSince = hiddenSinceRef.current;
      const hiddenDurationMs =
        hiddenSince != null ? Date.now() - hiddenSince : 0;

      const reconnect = shouldReconnectOnResume({
        enabled,
        hasEndpoint: !!endpoint,
        finished: finishedRef.current,
        eventType: evt?.type ?? 'visibilitychange',
        persisted: (evt as PageTransitionEvent | undefined)?.persisted ?? false,
        visibilityState: document.visibilityState,
        isConnected: isConnectedRef.current,
        isInitialized: isInitializedRef.current,
        hiddenDurationMs,
        freezeSuspectMs: FREEZE_SUSPECT_MS,
      });

      // Clear the hidden marker once visible so a later online/pageshow on the
      // same foreground session doesn't re-use a stale duration.
      if (document.visibilityState === 'visible') {
        hiddenSinceRef.current = null;
      }

      if (!reconnect) return;

      // The socket we're about to open is a freeze-recovery reconnect → use the
      // shorter resume watchdog.
      resumeReconnectRef.current = true;
      if (retryTimerRef.current) {
        window.clearTimeout(retryTimerRef.current);
        retryTimerRef.current = null;
      }
      // Drop any stalled socket so the main effect opens a fresh one.
      clearConnectWatchdog();
      clearSilenceWatchdog();
      if (wsRef.current) {
        const ws = wsRef.current;
        ws.onopen = null;
        ws.onmessage = null;
        ws.onerror = null;
        ws.onclose = null;
        try {
          ws.close();
        } catch {
          /* ignore */
        }
        wsRef.current = null;
      }
      setIsConnected(false);
      setRetryNonce((n) => n + 1);
    };

    document.addEventListener('visibilitychange', onResume);
    window.addEventListener('online', onResume);
    window.addEventListener('pageshow', onResume);
    return () => {
      document.removeEventListener('visibilitychange', onResume);
      window.removeEventListener('online', onResume);
      window.removeEventListener('pageshow', onResume);
    };
  }, [enabled, endpoint]);

  const isInitializedForCurrentEndpoint =
    isInitialized && initializedForEndpointRef.current === streamKey;

  // Serve `data` only when it belongs to the current endpoint. During the
  // paint between an endpoint switch and the effect reset, fall back to the
  // new endpoint's cached snapshot (if any) instead of leaking stale data.
  const dataForEndpoint =
    dataEndpointRef.current === streamKey
      ? data
      : keepSnapshotForEndpoint
        ? getWsSnapshot<T>(streamKey)
        : undefined;

  return {
    data: dataForEndpoint,
    isConnected,
    isInitialized: isInitializedForCurrentEndpoint,
    error,
    reconcile,
    flush,
  };
};
