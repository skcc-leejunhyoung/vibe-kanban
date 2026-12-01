// Browser open is the first indication of a successful upgrade. The optional
// DevTools trace splits that interval where handshake events are available.
export function streamTiming(
  route: 'account' | 'workspace-draft' | 'executor-options' | 'stream',
  stage: 'approval' | 'signing-session' | 'created' | 'open' | 'first-snapshot',
  started: number
) {
  if (import.meta.env.DEV) {
    console.debug(
      '[stream timing]',
      route,
      stage,
      Math.round(performance.now() - started)
    );
  }
}
