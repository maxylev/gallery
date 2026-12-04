// The URL fragment holds the view options and the open image, so a refresh
// reopens the same view.
// The fragment holds view options and the open image, so a refresh during
// an archive run reopens the same view. `via` is the chain of images whose
// similar results lead to the open one.
function readRoute() {
  const params = new URLSearchParams(location.hash.slice(1));
  const opts = { ...DEFAULTS };
  for (const key of Object.keys(DEFAULTS)) {
    let value = params.get(key);
    if (key === 'sort' && value === 'archive') value = 'oldest';
    if (key === 'similar') value = value?.toLowerCase();
    const valid = key === 'q' || key === 'tag' || (key === 'similar' ? ID.test(value || '') : ALLOWED[key].includes(value));
    if (value != null && valid) opts[key] = value;
  }
  const image = params.get('image')?.toLowerCase();
  const via = (params.get('via') || params.get('from') || '').toLowerCase().split('.').filter(id => ID.test(id));
  return { opts, image: ID.test(image || '') ? image : null, via };
}

function hashFor(route) {
  const params = new URLSearchParams();
  for (const [key, value] of Object.entries(options)) if (value !== DEFAULTS[key]) params.set(key, value);
  if (route) {
    params.set('image', route.image);
    if (route.via.length) params.set('via', route.via.join('.'));
  }
  const text = params.toString();
  return text ? `#${text}` : '';
}

// Opening the viewer and entering similar images add history entries;
// moving within one level replaces the current entry.
function navigate(route, { push = false, down = false } = {}) {
  const url = new URL(location.href);
  url.hash = hashFor(route);
  const previous = history.state?.gallery;
  // `depth` counts viewer entries pushed since the last grid entry, so closing
  // the viewer can go back exactly to the grid it was opened from.
  const state = push
    ? { depth: route ? (previous?.depth || 0) + 1 : 0, down }
    : route ? (previous || { depth: 0, down: false }) : { depth: 0, down: false };
  try {
    history[push ? 'pushState' : 'replaceState']({ gallery: state }, '', url.href);
  } catch {
    // Some browsers restrict the History API on file:// pages.
    if (url.href !== location.href) location.replace(url.href);
  }
  applyRoute();
}

function sameOptions(a, b) {
  return Object.keys(DEFAULTS).every(key => a[key] === b[key]);
}

function applyRoute() {
  const route = readRoute();
  if (!sameOptions(route.opts, options)) {
    options = route.opts;
    refreshGrid();
  }
  if (!route.image) {
    if (viewer.open) closeDialog();
    return;
  }
  if (typeof viewer.showModal !== 'function') return;
  let built = buildLevels(list, route.image, route.via) || buildLevels(list, route.image, []);
  if (!built && byId.has(route.image)) {
    options = { ...DEFAULTS };
    refreshGrid();
    built = buildLevels(list, route.image, route.via) || buildLevels(list, route.image, []);
  }
  if (!built) {
    navigate(null);
    return;
  }
  levels = built;
  if (!viewer.open) {
    setPanel(false);
    viewer.showModal();
    // Focus the dialog itself: keyboard shortcuts work at once, and no
    // button shows a focus ring until the user presses Tab.
    viewer.focus({ preventScroll: true });
  }
  render();
}

function buildLevels(base, image, via) {
  const result = [{ items: base.filter(item => item.path), parent: null, index: 0 }];
  for (const id of via) {
    const level = result[result.length - 1];
    const parent = byId.get(id);
    const index = parent ? level.items.indexOf(parent) : -1;
    if (index < 0 || !children(parent).length) return null;
    level.index = index;
    result.push({ items: children(parent), parent, index: 0 });
  }
  const last = result[result.length - 1];
  last.index = last.items.indexOf(byId.get(image));
  return last.index < 0 ? null : result;
}
