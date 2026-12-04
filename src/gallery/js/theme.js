// The theme switch: System (default), Light, or Dark, remembered per browser.
const THEME_KEY = 'yandex-gallery:theme';
const THEMES = ['system', 'light', 'dark'];
const themeButtons = [...document.querySelectorAll('[data-theme-choice]')];

function applyTheme(theme) {
  if (theme === 'system') delete document.documentElement.dataset.theme;
  else document.documentElement.dataset.theme = theme;
  for (const button of themeButtons) {
    button.setAttribute('aria-pressed', String(button.dataset.themeChoice === theme));
  }
}

function storedTheme() {
  try {
    const theme = localStorage.getItem(THEME_KEY);
    return THEMES.includes(theme) ? theme : 'system';
  } catch {
    return 'system';
  }
}

applyTheme(storedTheme());
for (const button of themeButtons) {
  button.addEventListener('click', () => {
    const theme = button.dataset.themeChoice;
    try {
      localStorage.setItem(THEME_KEY, theme);
    } catch {
      // The choice then lasts for this page only.
    }
    applyTheme(theme);
  });
}
