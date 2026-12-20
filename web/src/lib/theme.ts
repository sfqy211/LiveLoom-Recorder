// 主题：浅色 / 深色。首屏由 index.html 里的内联脚本先行应用，这里负责切换与持久化。

export type Theme = 'light' | 'dark';

export const THEME_STORAGE_KEY = 'liveloom-theme';

export const THEME_LABEL: Record<Theme, string> = {
  light: '浅色',
  dark: '深色',
};

export function getInitialTheme(): Theme {
  try {
    const stored = localStorage.getItem(THEME_STORAGE_KEY);
    if (stored === 'light' || stored === 'dark') return stored;
  } catch {
    // localStorage 不可用（隐私模式等），退回系统偏好
  }
  return typeof window !== 'undefined' && window.matchMedia?.('(prefers-color-scheme: dark)').matches
    ? 'dark'
    : 'light';
}

export function applyTheme(theme: Theme): void {
  document.documentElement.setAttribute('data-theme', theme);
  document.documentElement.style.colorScheme = theme;
}

export function storeTheme(theme: Theme): void {
  try {
    localStorage.setItem(THEME_STORAGE_KEY, theme);
  } catch {
    // 忽略持久化失败
  }
}
