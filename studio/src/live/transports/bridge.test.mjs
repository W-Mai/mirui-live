import assert from 'node:assert/strict';
import { test } from 'node:test';
import { bridgeTransport } from './bridge.js';

class Socket {
  static OPEN = 1;
  static CONNECTING = 0;
  static last;
  sent = [];
  readyState = Socket.OPEN;
  constructor(url) { this.url = url; Socket.last = this; }
  send(json) { this.sent.push(JSON.parse(json)); }
  emit(data) { this.onmessage({ data: JSON.stringify(data) }); }
  close() { this.readyState = 3; }
}

test('the bridge binds manifest queries, uploads and preview selection to the same device', async () => {
  const prev = { window: globalThis.window, WebSocket: globalThis.WebSocket };
  globalThis.window = { location: { hostname: 'localhost' } };
  globalThis.WebSocket = Socket;
  const events = [];
  const link = bridgeTransport.create(msg => events.push(msg));
  try {
    await link.connect();
    const ws = Socket.last;
    const welcome = session => ws.emit({ type: 'welcome', session });
    await assert.rejects(link.queryCaps(), /unavailable/);
    welcome(1);
    const stale = assert.rejects(link.queryCaps(), /changed/);
    welcome(2);
    await stale;
    const reply = link.queryCaps();
    const { request } = ws.sent.at(-1);
    const manifest = { type: 'caps_manifest', request, session: 2 };
    ws.emit({ ...manifest, session: 1, manifest_b64: 'BAUG' });
    ws.emit({ ...manifest, request: request - 1, manifest_b64: 'BAUG' });
    ws.emit({ ...manifest, manifest_b64: 'AAH+/w==' });
    const bytes = await reply;
    assert.deepEqual(bytes, Uint8Array.of(0, 1, 254, 255));
    link.uploadMirx(bytes, { session: 1, beforeBegin: () => true });
    link.uploadMirx(bytes, { session: 2, beforeBegin: () => false });
    assert.equal(ws.sent.at(-1).type, 'query_caps');
    link.uploadMirx(bytes, { session: 2, token: 'preset:pace', beforeBegin: () => true });
    assert.equal(ws.sent.at(-1).token, 'preset:pace');
    assert.equal(ws.sent.at(-1).mirx_b64, 'AAH+/w==');
    assert.equal(ws.sent.at(-1).session, 2);
    link.selectPreview(3);
    assert.deepEqual(ws.sent.at(-1), { type: 'select_preview', session: 2, index: 3, request: (request + 2) >>> 0 });
    welcome(2);
    assert.equal(events.length, 2);
    const report = { type: 'render_status', session: 2, error: 'device diagnostic' };
    ws.emit({ ...report, session: 1 });
    ws.emit(report);
    ws.emit({ ...report, error: null });
    assert.deepEqual(events.slice(2), [report, { ...report, error: null }]);
    const record = { type: 'log', level: 2, msg: '[sensor] 温度过高', session: 2 };
    ws.emit({ ...record, session: 1 });
    ws.emit(record);
    assert.deepEqual(events.filter(e => e.type === 'log'), [record]);
    const bad = assert.rejects(link.queryCaps(), /incomplete/);
    ws.emit({ ...manifest, request: ws.sent.at(-1).request, error: 'incomplete' });
    await bad;
    const closed = assert.rejects(link.queryCaps(), /changed/);
    ws.emit({ type: 'serial_status', connected: false });
    await closed;
    ws.emit(record);
    assert.deepEqual(events.filter(e => e.type === 'log'), [record]);
    await assert.rejects(link.queryCaps(), /unavailable/);
  } finally {
    await link.disconnect();
    Object.assign(globalThis, prev);
  }
});

function setupBridge(t, emit = () => {}) {
  const previous = { window: globalThis.window, WebSocket: globalThis.WebSocket };
  Socket.last = null;
  globalThis.window = { location: { hostname: '127.0.0.1' } };
  globalThis.WebSocket = Socket;
  const link = bridgeTransport.create(emit);
  t.after(async () => {
    await link.disconnect();
    Object.assign(globalThis, previous);
  });
  return link;
}

test('a standalone preview stays offline until the user selects the bridge', async t => {
  const link = setupBridge(t);
  t.mock.method(globalThis, 'fetch', async () => new Response(null));
  const schedule = t.mock.method(globalThis, 'setTimeout', () => 1);
  await link.connect({ interactive: false });
  assert.equal(Socket.last, null);
  await link.connect({ interactive: true });
  const first = Socket.last;
  assert.equal(first.url, 'ws://127.0.0.1:4174');
  first.close();
  first.onclose();
  assert.equal(schedule.mock.callCount(), 0, 'a refused connection must not start a retry loop');
  await link.reconnect();
  assert.notEqual(Socket.last, first);
});

test('a bridge-served Studio uses the advertised port and retries a dropped connection once', async t => {
  const link = setupBridge(t);
  const fetch = t.mock.method(globalThis, 'fetch', async () =>
    new Response(null, { headers: { 'Mirui-Live-Bridge': '4321' } }));
  const schedule = t.mock.method(globalThis, 'setTimeout', () => 1);
  await link.connect({ interactive: false });
  assert.equal(fetch.mock.calls[0].arguments[1].method, 'HEAD');
  const first = Socket.last;
  assert.equal(first.url, 'ws://127.0.0.1:4321');
  first.onopen();
  assert.deepEqual(first.sent, [], 'attaching a tab must not tear down the session just announced');
  await link.reconnect();
  assert.deepEqual(first.sent, [{ type: 'rescan_port' }]);
  first.close();
  first.onclose();
  assert.equal(schedule.mock.callCount(), 1);
  await schedule.mock.calls[0].arguments[0]();
  const second = Socket.last;
  assert.notEqual(first, second);
  assert.equal(second.url, first.url);
  second.close();
  second.onclose();
  assert.equal(schedule.mock.callCount(), 1);
});

test('late discovery cannot reopen a bridge after switching transports', async t => {
  const link = setupBridge(t);
  const { promise, resolve } = Promise.withResolvers();
  t.mock.method(globalThis, 'fetch', () => promise);
  const starting = link.connect({ interactive: false });
  await link.disconnect();
  resolve(new Response(null, { headers: { 'Mirui-Live-Bridge': '4174' } }));
  await starting;
  assert.equal(Socket.last, null);
});

test('only the current activation in this tab can acknowledge a module or preview', async t => {
  const events = [];
  const link = setupBridge(t, msg => events.push(msg));
  await link.connect();
  const ws = Socket.last;
  const session = 5;
  ws.emit({ type: 'welcome', session });
  const upload = token => {
    link.uploadMirx(Uint8Array.of(7), { session, token, beforeBegin: () => true });
    return { type: 'module_status', session, request: ws.sent.at(-1).request, ok: true, preview_idx: 0 };
  };
  const old = upload('preset:pace');
  const latest = upload('project:today');
  ws.emit(old);
  ws.emit({ ...latest, session: 4 });
  ws.emit(latest);
  ws.emit(latest);
  assert.deepEqual(events.slice(1), [latest]);
  let current = true;
  link.selectPreview(3, () => current);
  current = false;
  ws.emit({ type: 'preview_status', session, request: ws.sent.at(-1).request, ok: true, preview_idx: 3 });
  link.selectPreview(1);
  const fail = { type: 'preview_status', session, request: ws.sent.at(-1).request, ok: false, preview_idx: 1 };
  ws.emit(fail);
  assert.deepEqual(events.slice(1), [latest, fail]);
});
