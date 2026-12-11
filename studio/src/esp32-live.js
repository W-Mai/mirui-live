// Reactive Studio live-link façade supporting all transports:
// Local Bridge (WS) + shared browser-native Web Serial / WebHID / Web Bluetooth (BLE NUS).
// Built on the shared `createLiveLinkStore` from `W-Mai/mirui` (`vendor/mirui/docs/.vitepress/theme/live/store.js`).

import { createLiveLinkStore } from '@mirui-theme/live/store.js';
import { LIVE_TRANSPORTS } from './live/transports/index.js';

export const studioLiveLink = createLiveLinkStore(LIVE_TRANSPORTS, {
  defaultTransportId: 'bridge',
  storagePrefix: 'mirui-live',
  autoConnect: true,
});

export const espTransportId = studioLiveLink.transportId;
export const espSerialBaud = studioLiveLink.serialBaud;
export const espTransports = studioLiveLink.transports;
export const espConnected = studioLiveLink.connected;
export const espPort = studioLiveLink.port;
export const espDeviceName = studioLiveLink.deviceName;
export const espViewport = studioLiveLink.viewport;
export const espDeviceLayout = studioLiveLink.deviceLayout;
export const espFps = studioLiveLink.fps;
export const espHeapKb = studioLiveLink.heapKb;
export const espReloads = studioLiveLink.reloads;
export const espLastMs = studioLiveLink.lastMs;
export const espSyncEnabled = studioLiveLink.syncEnabled;
export const espStatusText = studioLiveLink.statusText;
export const espError = studioLiveLink.error;

export const onEspModelDelta = studioLiveLink.onModelDelta;
export const connectEspBridge = studioLiveLink.init;
export const espSelectTransport = studioLiveLink.selectTransport;
export const espSetSerialBaud = studioLiveLink.setSerialBaud;
export const espConnectDevice = studioLiveLink.connect;
export const espDisconnectDevice = studioLiveLink.disconnect;
export const espRescanPort = studioLiveLink.reconnect;
export const espPushMirx = studioLiveLink.pushMirx;
export const espSelectPreview = studioLiveLink.selectPreview;
export const espSetTheme = studioLiveLink.setTheme;
export const espSetColorToken = studioLiveLink.setColorToken;
export const espResetColorTokens = studioLiveLink.resetColorTokens;
export const espSetPlayback = studioLiveLink.setPlayback;
export const espSetModelField = studioLiveLink.setModelField;
export const espQueryLayout = studioLiveLink.queryLayout;
export const espQueryModels = studioLiveLink.queryModels;
export const espSetLocale = studioLiveLink.setLocale;
export const espSyncXray = studioLiveLink.syncXray;
export const espPointer = studioLiveLink.sendPointer;
