// Run with the local web open in the automation Chrome, then open the panel.
// node scripts/trace-stream-handshakes.mjs [debug-port] [page-index]
const [port = '9223', index = '0'] = process.argv.slice(2);
const targets = await (await fetch(`http://127.0.0.1:${Number(port)}/json/list`)).json();
const page = targets.filter((target) => target.type === 'page')[Number(index)];
if (!page) throw new Error('No page at the selected index');
const cdp = new WebSocket(page.webSocketDebuggerUrl);
const sockets = new Map();
cdp.onopen = () => cdp.send(JSON.stringify({ id: 1, method: 'Network.enable' }));
cdp.onmessage = ({ data }) => {
  const { method, params } = JSON.parse(data);
  if (!params) return;
  const id = params.requestId;
  if (method === 'Network.webSocketCreated') {
    const path = new URL(params.url).pathname;
    if (!path.includes('/api/')) return;
    const route = path.includes('/scratch/DRAFT_WORKSPACE/') ? 'workspace-draft'
      : path.endsWith('/agents/discovered-options/ws') ? 'executor-options' : 'stream';
    sockets.set(id, { route, created: Date.now() });
    return;
  }
  const socket = sockets.get(id);
  if (!socket) return;
  // Created has no CDP timestamp. Its local receipt approximates creation time.
  if (method === 'Network.webSocketWillSendHandshakeRequest') {
    socket.sent = params.timestamp;
    console.log(socket.route, 'before-upgrade-ms', Math.max(0, Math.round(params.wallTime * 1000 - socket.created)));
  } else if (method === 'Network.webSocketHandshakeResponseReceived' && socket.sent !== undefined) {
    console.log(socket.route, 'upgrade-response-ms', Math.round((params.timestamp - socket.sent) * 1000));
  } else if (method === 'Network.webSocketClosed') {
    sockets.delete(id);
  }
};
