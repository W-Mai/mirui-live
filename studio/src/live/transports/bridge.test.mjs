import assert from 'node:assert/strict';
import { test } from 'node:test';
import { bridgeTransport } from './bridge.js';

class Socket {
  static OPEN = 1;
  static CONNECTING = 0;
  static last;
  sent = [];
  readyState = Socket.OPEN;
  constructor() { Socket.last = this; }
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
    link.uploadMirx(bytes, { session: 2, beforeBegin: () => true });
    assert.equal(ws.sent.at(-1).mirx_b64, 'AAH+/w==');
    assert.equal(ws.sent.at(-1).session, 2);
    link.selectPreview(3);
    assert.deepEqual(ws.sent.at(-1), { type: 'select_preview', session: 2, index: 3 });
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
