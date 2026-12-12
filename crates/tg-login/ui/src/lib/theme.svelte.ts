// Day and night themes: follows the system until the user picks one.

const KEY = 'telegram-mcp-setup-theme';
const media = matchMedia('(prefers-color-scheme: dark)');

function initial(): 'light' | 'dark' {
  const saved = localStorage.getItem(KEY);
  if (saved === 'light' || saved === 'dark') return saved;
  return media.matches ? 'dark' : 'light';
}

export const theme = $state({ value: initial() });

export function applyTheme() {
  document.documentElement.dataset.theme = theme.value;
}

export function toggleTheme() {
  theme.value = theme.value === 'dark' ? 'light' : 'dark';
  localStorage.setItem(KEY, theme.value);
  applyTheme();
}

media.addEventListener('change', (e) => {
  if (localStorage.getItem(KEY)) return;
  theme.value = e.matches ? 'dark' : 'light';
  applyTheme();
});
