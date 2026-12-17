// Pluggable Studio transport registry: optional Local Bridge (WS) controlled by
// `VITE_LIVE_BRIDGE` + shared browser-native transports from `vendor/mirui`.

import { WEB_LIVE_TRANSPORTS } from '@mirui-theme/live/transports/index.js';
import { STUDIO_BRIDGE_TRANSPORTS } from '@studio-bridge-transport';

export const LIVE_TRANSPORTS = [...STUDIO_BRIDGE_TRANSPORTS, ...WEB_LIVE_TRANSPORTS];

export function getTransportProvider(id) {
  return LIVE_TRANSPORTS.find((t) => t.id === id) || LIVE_TRANSPORTS[0];
}
