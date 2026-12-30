// Local `mirui-live-bridge` WebSocket transport (supports Serial & TCP behind the bridge daemon).

function bytesToBase64(bytes) {
  let binary = '';
  const chunk = 0x8000;
  for (let i = 0; i < bytes.length; i += chunk) {
    binary += String.fromCharCode.apply(null, bytes.subarray(i, i + chunk));
  }
  return btoa(binary);
}

export const bridgeTransport = {
  id: 'bridge',
  label: 'Local Bridge (WS)',
  labelZh: '本地 Bridge (WS)',
  shortLabel: 'WS',
  description: 'Connect via local mirui-live-bridge (Serial / TCP)',
  descriptionZh: '通过本地 mirui-live-bridge 桥接（支持串口 / TCP）',
  needsUserGesture: false,
  isSupported: () => typeof window !== 'undefined' && typeof WebSocket !== 'undefined',

  create(onEvent) {
    let ws = null;
    let port = 4174;
    let reconnectTimer = null;
    let closed = false;
    let session = 0;
    let pending = null;
    let pendingApiDesc = null;
    let pendingPin = null;
    let activation = null;
    let request = crypto.getRandomValues(new Uint32Array(1))[0];

    function reset() {
      session = 0;
      activation = null;
      if (pending) {
        clearTimeout(pending.timer);
        pending.reject(new Error('Device session changed'));
        pending = null;
      }
      if (pendingApiDesc) {
        clearTimeout(pendingApiDesc.timer);
        pendingApiDesc.reject(new Error('Device session changed'));
        pendingApiDesc = null;
      }
      if (pendingPin) {
        clearTimeout(pendingPin.timer);
        pendingPin.reject(new Error('Device session changed'));
        pendingPin = null;
      }
    }

    function acceptPage(msg) {
      if (!pending || msg.request !== pending.request || msg.session !== session) return;
      const { resolve, reject, timer } = pending;
      pending = null;
      clearTimeout(timer);
      if (msg.error) return reject(new Error(msg.error));
      const b64 = msg.manifest_b64;
      if (!b64 || typeof b64 !== 'string' || b64.length > Math.ceil(1048576 / 3) * 4) {
        return reject(new Error('Invalid native manifest'));
      }
      try {
        resolve(Uint8Array.from(atob(b64), ch => ch.charCodeAt(0)));
      } catch (err) {
        reject(err);
      }
    }

    function acceptApiDesc(msg) {
      if (!pendingApiDesc || msg.request !== pendingApiDesc.request || msg.session !== session) return;
      const { resolve, reject, timer } = pendingApiDesc;
      pendingApiDesc = null;
      clearTimeout(timer);
      if (msg.error) return reject(new Error(msg.error));
      const b64 = msg.desc_b64;
      if (!b64 || typeof b64 !== 'string' || b64.length > Math.ceil(131072 / 3) * 4) {
        return reject(new Error('Invalid API description'));
      }
      try {
        resolve(Uint8Array.from(atob(b64), ch => ch.charCodeAt(0)));
      } catch (err) {
        reject(err);
      }
    }

    function acceptPinStatus(msg) {
      if (!pendingPin || msg.request !== pendingPin.request || msg.session !== session) return;
      const { resolve, reject, timer } = pendingPin;
      pendingPin = null;
      clearTimeout(timer);
      if (!msg.ok) return reject(new Error(msg.error || 'PinModule failed'));
      resolve({ pinned: Boolean(msg.pinned), bytes: Number(msg.bytes) || 0 });
    }

    const sendJson = (obj) => {
      if (ws && ws.readyState === WebSocket.OPEN) {
        ws.send(JSON.stringify(obj));
      }
    };

    function activate(command, valid) {
      if (!session || ws?.readyState !== WebSocket.OPEN || (valid && !valid())) return;
      request = (request + 1) >>> 0;
      activation = { request, valid };
      sendJson({ ...command, session, request });
    }

    // A standalone preview has no bridge. Only the bridge's own HTTP
    // server advertises a WebSocket port. An explicit selection can still
    // connect from a separate development server.
    async function connect({ interactive = true } = {}) {
      if (closed || ws || typeof window === 'undefined') return;
      if (!interactive) {
        let response;
        try {
          response = await fetch('/', { method: 'HEAD', cache: 'no-store' });
        } catch {
          return;
        }
        const advertised = Number(response.headers.get('Mirui-Live-Bridge'));
        if (closed || ws || !response.ok || !Number.isInteger(advertised) || advertised < 1 || advertised > 65535) return;
        port = advertised;
      }
      clearTimeout(reconnectTimer);
      const socket = new WebSocket(`ws://${window.location.hostname || '127.0.0.1'}:${port}`);
      ws = socket;
      let opened = false;
      ws.onopen = () => {
        if (socket !== ws) return;
        opened = true;
        // The bridge announces its current session as soon as we attach.
        // Only an explicit reconnect should reopen the device.
      };

      ws.onmessage = (ev) => {
        if (socket !== ws || closed) return;
        let msg;
        try {
          msg = JSON.parse(ev.data);
        } catch {
          return;
        }
        if ((msg?.type === 'render_status' || msg?.type === 'log' || msg?.type === 'display_changed') && (!session || msg.session !== session)) return;
        if (msg?.type === 'caps_manifest') return acceptPage(msg);
        if (msg?.type === 'api_desc') return acceptApiDesc(msg);
        if (msg?.type === 'pin_status') return acceptPinStatus(msg);
        if (msg?.type === 'module_status' || msg?.type === 'preview_status') {
          if (!activation || msg.session !== session || msg.request !== activation.request) return;
          const { valid } = activation;
          activation = null;
          if (valid && !valid()) return;
        }
        if (msg?.type === 'serial_status' && !msg.connected) reset();
        if (msg?.type === 'welcome') {
          if (session && msg.session === session) return;
          reset();
          session = msg.session;
        }
        onEvent(msg);
      };

      ws.onclose = () => {
        if (socket !== ws) return;
        ws = null;
        reset();
        onEvent({
          type: 'serial_status',
          connected: false,
          port: '',
          error: '',
          offlineLabel: 'Bridge 离线',
        });
        if (opened && !closed) reconnectTimer = setTimeout(connect, 1500);
      };
    }

    return {
      connect,
      reconnect: () => {
        if (!ws) return connect();
        reset();
        sendJson({ type: 'rescan_port' });
      },
      disconnect: async () => {
        closed = true;
        reset();
        clearTimeout(reconnectTimer);
        if (ws) {
          // Ask local bridge to release the serial port so browser WebSerial can open it immediately.
          sendJson({ type: 'release_port' });
          ws.onclose = null;
          try {
            ws.close();
          } catch {}
          ws = null;
        }
      },
      queryCaps: () => new Promise((resolve, reject) => {
        if (!session || ws?.readyState !== WebSocket.OPEN || pending) {
          reject(new Error('Device session unavailable'));
          return;
        }
        request = (request + 1) >>> 0;
        const timer = setTimeout(() => {
          pending = null;
          reject(new Error('Manifest query timed out'));
        }, 5000);
        pending = { request, resolve, reject, timer };
        sendJson({ type: 'query_caps', session, request });
      }),
      queryApiDesc: (namespace) => new Promise((resolve, reject) => {
        if (!session || ws?.readyState !== WebSocket.OPEN || pendingApiDesc) {
          reject(new Error('Device session unavailable'));
          return;
        }
        request = (request + 1) >>> 0;
        const timer = setTimeout(() => {
          pendingApiDesc = null;
          reject(new Error('API description query timed out'));
        }, 5000);
        pendingApiDesc = { request, resolve, reject, timer };
        sendJson({ type: 'query_api_desc', session, request, namespace: String(namespace || '') });
      }),
      setPowerLevel: (level) =>
        sendJson({ type: 'set_power_level', level: Math.max(0, Math.min(4, Number(level) || 0)) }),
      pinModule: (pin = true) => new Promise((resolve, reject) => {
        if (!session || ws?.readyState !== WebSocket.OPEN || pendingPin) {
          reject(new Error('Device session unavailable'));
          return;
        }
        request = (request + 1) >>> 0;
        const timer = setTimeout(() => {
          pendingPin = null;
          reject(new Error('PinModule timed out'));
        }, 7000);
        pendingPin = { request, resolve, reject, timer };
        sendJson({ type: 'pin_module', session, request, pin: Boolean(pin) });
      }),
      uploadMirx: (bytes, opts = {}) => {
        if (!session || session !== opts.session || !opts.beforeBegin?.()) return;
        activate({
          type: 'upload_mirx',
          token: opts.token,
          mirx_b64: bytesToBase64(bytes),
          preview_idx: opts.previewIdx ?? 0,
          dark: Boolean(opts.dark ?? true),
          theme: opts.themeId || 'studio',
          force: Boolean(opts.force),
          full: Boolean(opts.forceFull),
        }, opts.valid);
      },
      selectPreview: (index, valid) => activate({ type: 'select_preview', index }, valid),
      setTheme: (dark, theme) => sendJson({ type: 'set_theme', dark: Boolean(dark), theme: theme || 'studio' }),
      setColorToken: (name, r, g, b, a = 255) => sendJson({ type: 'set_color_token', name, r, g, b, a }),
      resetColorTokens: () => sendJson({ type: 'reset_color_tokens' }),
      setLocale: (tag) => sendJson({ type: 'set_locale', tag }),
      setXray: (payload) => sendJson({ type: 'set_xray', ...payload }),
      sendPointer: (kind, x, y) => sendJson({ type: 'pointer', kind, x, y }),
      setModelField: (slot, fieldIdx, value, kind = '') =>
        sendJson({ type: 'set_model_field', slot, field_idx: fieldIdx, value: String(value), kind }),
      setPlayback: (paused, timeScale) =>
        sendJson({ type: 'set_playback', paused: Boolean(paused), time_scale: Number(timeScale || 1) }),
      queryLayout: () => sendJson({ type: 'query_layout' }),
      queryModels: () => sendJson({ type: 'query_models' }),
    };
  },
};
