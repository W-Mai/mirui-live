<script setup>
import MirvmPlayground from './theme/MirvmPlayground.vue';
</script>

<template>
  <div class="esp-studio-host">
    <MirvmPlayground mode="studio" initial-preset="esp_hud" />
  </div>
</template>

<style>
:root,
:root.dark {
  --vp-nav-height: 0px;
}

html, body, #app, .esp-studio-host {
  margin: 0;
  padding: 0;
  width: 100vw;
  height: 100dvh;
  overflow: hidden;
  background: var(--vp-c-bg);
  color: var(--vp-c-text-1);
}

.esp-studio-host .mv-host.mv-mode-studio,
.esp-studio-host .mv-studio.mv-mode-studio {
  width: 100vw !important;
  height: 100dvh !important;
  min-height: 100dvh !important;
  max-width: none !important;
  margin: 0 !important;
  border-radius: 0 !important;
  border: none !important;
}
</style>
