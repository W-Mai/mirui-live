// Reactive Studio live-link instance built on `W-Mai/mirui`'s shared store.

import { createLiveLinkStore } from '@mirui-theme/live/store.js';
import { LIVE_TRANSPORTS } from './live/transports/index.js';

export const studioLiveLink = createLiveLinkStore(LIVE_TRANSPORTS, {
  defaultTransportId: LIVE_TRANSPORTS[0]?.id || 'webserial',
  storagePrefix: 'mirui-live',
  autoConnect: true,
});
