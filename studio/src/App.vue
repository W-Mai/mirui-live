<script setup>
import MirvmPlayground from '@mirui-theme/MirvmPlayground.vue';
import { COMPACT_CATEGORIES, COMPACT_PRESETS } from '@studio-compact-presets';
import { studioLiveLink } from './live-link.js';
import { toggleStudioAppearance } from './vitepress-shim.js';

const initialPreset = __STUDIO_INITIAL_PRESET__;
</script>

<template>
  <div class="live-studio-host">
    <MirvmPlayground
      mode="studio"
      :initial-preset="initialPreset"
      :live-link="studioLiveLink"
      :extra-categories="COMPACT_CATEGORIES"
      :extra-presets="COMPACT_PRESETS"
    >
      <template #toolbar-extra="{ dark, zh }">
        <button
          type="button"
          class="mv-btn subtle mv-icon-btn"
          :title="dark ? (zh ? '切到浅色界面' : 'Switch to Light UI') : (zh ? '切到深色界面' : 'Switch to Dark UI')"
          @click="toggleStudioAppearance"
        >
          <svg v-if="dark" width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden="true">
            <path d="M12.8 9.8A5.2 5.2 0 1 1 6.2 3.2a4.2 4.2 0 0 0 6.6 6.6z" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round" />
          </svg>
          <svg v-else width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden="true">
            <circle cx="8" cy="8" r="3" stroke="currentColor" stroke-width="1.4" />
            <path d="M8 2v1.6M8 12.4V14M2 8h1.6M12.4 8H14M3.8 3.8l1.1 1.1M11.1 11.1l1.1 1.1M12.2 3.8l-1.1 1.1M4.9 11.1l-1.1 1.1" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" />
          </svg>
        </button>
      </template>
    </MirvmPlayground>
  </div>
</template>

<style>
:root,
:root.dark {
  --vp-nav-height: 0px;
}

html, body, #app, .live-studio-host {
  margin: 0;
  padding: 0;
  width: 100vw;
  height: 100dvh;
  overflow: hidden;
  background: var(--vp-c-bg);
  color: var(--vp-c-text-1);
}

.live-studio-host .mv-host.mv-mode-studio,
.live-studio-host .mv-studio.mv-mode-studio {
  width: 100vw !important;
  height: 100dvh !important;
  min-height: 100dvh !important;
  max-width: none !important;
  margin: 0 !important;
  border-radius: 0 !important;
  border: none !important;
}
</style>
