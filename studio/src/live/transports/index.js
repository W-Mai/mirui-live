// Pluggable Studio transport registry: Local Bridge (WS) + shared browser-native transports
// (Web Serial, WebHID, Web Bluetooth) from the `vendor/mirui` sparse submodule.

import { WEB_LIVE_TRANSPORTS } from '@mirui-theme/live/transports/index.js';
import { bridgeTransport } from './bridge.js';

export const LIVE_TRANSPORTS = [bridgeTransport, ...WEB_LIVE_TRANSPORTS];

export function getTransportProvider(id) {
  return LIVE_TRANSPORTS.find((t) => t.id === id) || bridgeTransport;
}
