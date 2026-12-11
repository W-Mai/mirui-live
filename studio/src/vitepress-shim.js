import { ref } from 'vue';

const storedDark = typeof localStorage !== 'undefined' ? localStorage.getItem('mirui-esp-studio-dark') : null;
const isDark = ref(storedDark == null ? true : storedDark === '1');
const lang = ref('zh-CN');

function applyDocTheme(dark) {
  if (typeof document === 'undefined') return;
  document.documentElement.classList.toggle('dark', dark);
  document.documentElement.dataset.theme = dark ? 'dark' : 'light';
}

applyDocTheme(isDark.value);

export function toggleStudioAppearance() {
  isDark.value = !isDark.value;
  applyDocTheme(isDark.value);
  try {
    localStorage.setItem('mirui-esp-studio-dark', isDark.value ? '1' : '0');
  } catch {}
}

export function useData() {
  return { isDark, lang };
}

export function withBase(p) {
  return p;
}
