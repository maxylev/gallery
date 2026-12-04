// Scroll persistence and startup.
const memoryKey = `yandex-gallery:${location.pathname}`;
function remember() {
  try {
    sessionStorage.setItem(memoryKey, JSON.stringify({ y: window.scrollY, shown }));
  } catch {
    // Storage can be unavailable for local files.
  }
}
let rememberQueued = false;
window.addEventListener('scroll', () => {
  if (rememberQueued) return;
  rememberQueued = true;
  setTimeout(() => {
    rememberQueued = false;
    remember();
  }, 250);
}, { passive: true });
window.addEventListener('pagehide', remember);

let saved = null;
try {
  saved = JSON.parse(sessionStorage.getItem(memoryKey) || 'null');
} catch {
  saved = null;
}
options = readRoute().opts;
refreshGrid(Math.max(PAGE, Number(saved?.shown) || 0));
if (saved?.y) requestAnimationFrame(() => window.scrollTo(0, saved.y));
window.addEventListener('popstate', applyRoute);
window.addEventListener('hashchange', applyRoute);
applyRoute();
