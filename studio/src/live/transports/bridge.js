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
    let reconnectTimer = null;
    let closed = false;

    const sendJson = (obj) => {
      if (ws && ws.readyState === WebSocket.OPEN) {
        ws.send(JSON.stringify(obj));
      }
    };

    const connect = async () => {
      if (closed || typeof window === 'undefined') return;
      if (ws && (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING)) return;

      const url = `ws://${window.location.hostname || '127.0.0.1'}:4174`;
      ws = new WebSocket(url);

      ws.onopen = () => {
        sendJson({ type: 'rescan_port' });
        sendJson({ type: 'ping' });
      };

      ws.onmessage = (ev) => {
        try {
          const msg = JSON.parse(ev.data);
          onEvent(msg);
        } catch {
          // ignore malformed JSON
        }
      };

      ws.onclose = () => {
        onEvent({
          type: 'serial_status',
          connected: false,
          port: '',
          error: '',
          offlineLabel: 'Bridge 离线',
        });
        if (!closed) {
          clearTimeout(reconnectTimer);
          reconnectTimer = setTimeout(connect, 1500);
        }
      };
    };

    return {
      connect,
      reconnect: () => sendJson({ type: 'rescan_port' }),
      disconnect: async () => {
        closed = true;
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
      uploadMirx: (bytes, opts = {}) =>
        sendJson({
          type: 'upload_mirx',
          mirx_b64: bytesToBase64(bytes),
          preview_idx: opts.previewIdx ?? 0,
          dark: Boolean(opts.dark ?? true),
          theme: opts.themeId || 'studio',
          force: Boolean(opts.force),
        }),
      selectPreview: (index) => sendJson({ type: 'select_preview', index }),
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
