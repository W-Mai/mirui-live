import { ref } from 'vue';

const ESP_W = 128;
const ESP_H = 128;
const STAGE_PAD = 14;

export const espConnected = ref(false);
export const espPort = ref('');
export const espFps = ref(0);
export const espHeapKb = ref(0);
export const espReloads = ref(0);
export const espLastMs = ref(0);
export const espSyncEnabled = ref(true);
export const espStatusText = ref('Connecting…');
export const espDeviceName = ref('ESP32-C3');
export const espViewport = ref({ w: ESP_W, h: ESP_H });
export const espDeviceLayout = ref({ w: ESP_W, h: ESP_H, nodes: [] });
export const espError = ref('');

let ws = null;
let reconnectTimer = null;
let pushTimer = null;
let lastMirxPayload = null;
let lastTokenOverrides = new Map();
let lastXrayKey = '';
let lastXrayArgs = null;
const modelDeltaListeners = new Set();

export function onEspModelDelta(fn) {
  modelDeltaListeners.add(fn);
  return () => modelDeltaListeners.delete(fn);
}

function bytesToBase64(bytes) {
  let binary = '';
  const chunk = 0x8000;
  for (let i = 0; i < bytes.length; i += chunk) {
    binary += String.fromCharCode.apply(null, bytes.subarray(i, i + chunk));
  }
  return btoa(binary);
}

function wsSend(obj) {
  if (ws && ws.readyState === WebSocket.OPEN) {
    ws.send(JSON.stringify(obj));
  }
}

export function connectEspBridge() {
  if (typeof window === 'undefined') return;
  if (ws && (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING)) return;

  const url = `ws://${window.location.hostname || '127.0.0.1'}:4174`;
  ws = new WebSocket(url);

  ws.onopen = () => {
    wsSend({ type: 'ping' });
  };

  ws.onmessage = (ev) => {
    let msg;
    try {
      msg = JSON.parse(ev.data);
    } catch {
      return;
    }

    if (msg.type === 'serial_status') {
      const wasConnected = espConnected.value;
      espConnected.value = Boolean(msg.connected);
      espPort.value = msg.port || '';
      espError.value = msg.error || '';
      espStatusText.value = msg.connected
        ? `${espDeviceName.value} · ${(msg.port || 'Link').replace('/dev/', '')}`
        : 'Device Offline';
      const isVisible = typeof document === 'undefined' || document.visibilityState === 'visible';
      if (msg.connected && !wasConnected && espSyncEnabled.value && isVisible) {
        if (lastMirxPayload && !espError.value) {
          wsSend({ type: 'upload_mirx', ...lastMirxPayload, force: true });
        }
        for (const [name, rgba] of lastTokenOverrides.entries()) {
          wsSend({ type: 'set_color_token', name, ...rgba });
        }
        if (lastXrayArgs) {
          espSyncXray(lastXrayArgs, true);
        }
      }
    } else if (msg.type === 'welcome') {
      espConnected.value = true;
      if (msg.device_name) espDeviceName.value = msg.device_name;
      if (msg.w && msg.h) espViewport.value = { w: Number(msg.w), h: Number(msg.h) };
      if (msg.free_heap) espHeapKb.value = Math.round(Number(msg.free_heap) / 1024);
      espStatusText.value = `${espDeviceName.value} · ${(espPort.value || 'Link').replace('/dev/', '')}`;
    } else if (msg.type === 'pong') {
      espConnected.value = true;
      espFps.value = Number(msg.fps || 0);
      espHeapKb.value = Math.round(Number(msg.free_heap || 0) / 1024);
      espReloads.value = Number(msg.reloads || 0);
    } else if (msg.type === 'module_status') {
      espLastMs.value = Number(msg.load_ms || 0);
      if (msg.free_heap) espHeapKb.value = Math.round(Number(msg.free_heap) / 1024);
      if (msg.ok) {
        espError.value = '';
        if (lastXrayArgs) espSyncXray(lastXrayArgs, true);
      } else {
        espError.value = msg.msg || 'ESP32 load error';
      }
    } else if (msg.type === 'telemetry') {
      espFps.value = Number(msg.fps || 0);
      espHeapKb.value = Math.round(Number(msg.free_heap || 0) / 1024);
      espReloads.value = Number(msg.reloads || 0);
    } else if (msg.type === 'layout_snapshot') {
      espDeviceLayout.value = {
        w: Number(msg.w || espViewport.value.w),
        h: Number(msg.h || espViewport.value.h),
        nodes: Array.isArray(msg.nodes) ? msg.nodes : [],
      };
    } else if (msg.type === 'model_delta') {
      for (const fn of modelDeltaListeners) {
        try {
          fn(msg);
        } catch {
          // ignore listener error
        }
      }
    }
  };

  ws.onclose = () => {
    espConnected.value = false;
    espStatusText.value = 'Bridge 离线';
    clearTimeout(reconnectTimer);
    reconnectTimer = setTimeout(connectEspBridge, 1500);
  };
}

export function espRescanPort() {
  wsSend({ type: 'rescan_port' });
}

export function espPushMirx(bytes, { previewIdx = 0, dark = true, themeId = '', force = false } = {}) {
  if (!bytes || !bytes.length) return;
  const payload = {
    mirx_b64: bytesToBase64(bytes),
    preview_idx: previewIdx,
    dark: Boolean(dark),
    theme: themeId || 'studio',
    force: Boolean(force),
  };
  lastMirxPayload = payload;
  if (!espConnected.value || !espSyncEnabled.value) return;
  clearTimeout(pushTimer);
  pushTimer = setTimeout(() => {
    if (espConnected.value && espSyncEnabled.value && lastMirxPayload) {
      wsSend({ type: 'upload_mirx', ...lastMirxPayload });
      lastMirxPayload.force = false;
    }
  }, force ? 10 : 60);
}

export function espSelectPreview(index) {
  if (lastMirxPayload) lastMirxPayload.preview_idx = index;
  if (!espConnected.value || !espSyncEnabled.value) return;
  wsSend({ type: 'select_preview', index });
}

export function espSetTheme(dark, themeId = '') {
  lastTokenOverrides.clear();
  if (lastMirxPayload) {
    lastMirxPayload.dark = Boolean(dark);
    lastMirxPayload.theme = themeId || 'studio';
  }
  if (!espConnected.value || !espSyncEnabled.value) return;
  wsSend({ type: 'set_theme', dark: Boolean(dark), theme: themeId || 'studio' });
}

export function espSetColorToken(name, r, g, b, a = 255) {
  if (!name) return;
  const rgba = { r: Number(r) & 255, g: Number(g) & 255, b: Number(b) & 255, a: Number(a) & 255 };
  lastTokenOverrides.set(name, rgba);
  if (!espConnected.value || !espSyncEnabled.value) return;
  wsSend({ type: 'set_color_token', name, ...rgba });
}

export function espResetColorTokens() {
  lastTokenOverrides.clear();
  if (!espConnected.value || !espSyncEnabled.value) return;
  wsSend({ type: 'reset_color_tokens' });
}

export function espSetPlayback(paused, timeScale) {
  if (!espConnected.value || !espSyncEnabled.value) return;
  wsSend({ type: 'set_playback', paused: Boolean(paused), time_scale: Number(timeScale || 1) });
}

export function espSetModelField(slot, fieldIdx, rawValue, kind = '') {
  if (!espConnected.value || !espSyncEnabled.value) return;
  wsSend({
    type: 'set_model_field',
    slot: Number(slot),
    field_idx: Number(fieldIdx),
    value: String(rawValue),
    kind: String(kind || ''),
  });
}

export function espQueryLayout() {
  if (!espConnected.value) return;
  wsSend({ type: 'query_layout' });
}

export function espQueryModels() {
  if (!espConnected.value) return;
  wsSend({ type: 'query_models' });
}

export function espSetLocale(tag) {
  if (!espConnected.value || !espSyncEnabled.value) return;
  wsSend({ type: 'set_locale', tag: String(tag || 'en-US') });
}

function classifyKind(kindStr) {
  const k = (kindStr || '').toLowerCase();
  if (k.includes('text')) return 1;
  if (k.includes('button') || k.includes('slider') || k.includes('switch') || k.includes('input')) return 2;
  if (k.includes('canvas') || k.includes('image') || k.includes('sprite') || k.includes('icon')) return 3;
  return 0;
}

/**
 * Compute coordinate mapping from the Web canvas's inner mounted preview root
 * onto the ESP32 128x128 physical screen.
 * When Web viewport is 156x156 (128 + 14*2 stage_shell padding), scale is 1.0 (exact 1:1!).
 * At any other Web size, smoothly maps Web inner preview rect -> 128x128 so X-Ray still aligns.
 */
function computeStageTransform(nodes, canvasW, canvasH) {
  const rootNode = Array.isArray(nodes) ? nodes.find((n) => n.depth === 2) : null;
  if (rootNode && rootNode.w > 0 && rootNode.h > 0) {
    return {
      ox: rootNode.x,
      oy: rootNode.y,
      sx: ESP_W / rootNode.w,
      sy: ESP_H / rootNode.h,
    };
  }
  const innerW = Math.max(1, (canvasW || 156) - STAGE_PAD * 2);
  const innerH = Math.max(1, (canvasH || 156) - STAGE_PAD * 2);
  return {
    ox: STAGE_PAD,
    oy: STAGE_PAD,
    sx: ESP_W / innerW,
    sy: ESP_H / innerH,
  };
}

function mapRect(node, tf) {
  if (!node) return null;
  const x = Math.round((node.x - tf.ox) * tf.sx);
  const y = Math.round((node.y - tf.oy) * tf.sy);
  const w = Math.max(1, Math.round(node.w * tf.sx));
  const h = Math.max(1, Math.round(node.h * tf.sy));
  return { x, y, w, h };
}

export function espSyncXray(args, force = false) {
  lastXrayArgs = args;
  if (!espConnected.value || !espSyncEnabled.value) return;

  const { enabled, nodes = [], hovered = null, selected = null, canvasW = 156, canvasH = 156 } = args || {};
  const tf = computeStageTransform(nodes, canvasW, canvasH);

  // Exclude outer host stage_shell (depth < 2) from ESP32 wireframes
  const innerNodes = Array.isArray(nodes) ? nodes.filter((n) => n.depth >= 2 && n.w > 0 && n.h > 0) : [];
  const selNode = selected && selected.depth >= 2 ? selected : null;
  const hovNode = hovered && hovered.depth >= 2 ? hovered : null;
  const focus = hovNode || selNode;
  const pad = focus && Array.isArray(focus.pad)
    ? [
        Math.max(0, Math.min(255, Math.round(focus.pad[0] * tf.sy))),
        Math.max(0, Math.min(255, Math.round(focus.pad[1] * tf.sx))),
        Math.max(0, Math.min(255, Math.round(focus.pad[2] * tf.sy))),
        Math.max(0, Math.min(255, Math.round(focus.pad[3] * tf.sx))),
      ]
    : [0, 0, 0, 0];

  const payload = {
    type: 'set_xray',
    enabled: Boolean(enabled),
    show_all: Boolean(enabled),
    show_padding: Boolean(enabled),
    selected: mapRect(selNode, tf),
    hovered: mapRect(hovNode, tf),
    pad,
    boxes: enabled
      ? innerNodes.slice(0, 24).map((n) => ({
          ...mapRect(n, tf),
          kind: classifyKind(n.kind),
        }))
      : [],
  };

  const key = JSON.stringify(payload);
  if (!force && key === lastXrayKey) return;
  lastXrayKey = key;
  wsSend(payload);
}

export function espPointer(kind, clientX, clientY, canvasEl, nodes) {
  if (!espConnected.value || !espSyncEnabled.value || !canvasEl) return;
  const rect = canvasEl.getBoundingClientRect();
  if (!rect.width || !rect.height) return;
  const logicalX = ((clientX - rect.left) / rect.width) * (canvasEl.clientWidth || rect.width);
  const logicalY = ((clientY - rect.top) / rect.height) * (canvasEl.clientHeight || rect.height);
  const tf = computeStageTransform(nodes, canvasEl.clientWidth || rect.width, canvasEl.clientHeight || rect.height);
  const ex = Math.max(0, Math.min(ESP_W - 1, Math.round((logicalX - tf.ox) * tf.sx)));
  const ey = Math.max(0, Math.min(ESP_H - 1, Math.round((logicalY - tf.oy) * tf.sy)));
  wsSend({ type: 'pointer', kind, x: ex, y: ey });
}
