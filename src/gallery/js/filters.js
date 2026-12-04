// View options (status, shape, text, sort) and the header that controls them.
// `similar` limits the grid to the similar images of one image ID.
const DEFAULTS = { status: 'all', show: 'all', sort: 'newest', q: '', similar: '' };
const ALLOWED = {
  status: Object.keys(STATUS_LABELS),
  show: ['all', 'landscape', 'portrait', 'square', 'animated', 'similar'],
  sort: ['newest', 'oldest', 'largest', 'filesize', 'similar'],
};
let options = { ...DEFAULTS };

function matches(item, opts) {
  if (opts.status === 'all' ? !item.path : item.status !== opts.status) return false;
  switch (opts.show) {
    case 'landscape': if (item.ratio <= 1.05) return false; break;
    case 'portrait': if (item.ratio >= 0.95) return false; break;
    case 'square': if (item.ratio < 0.95 || item.ratio > 1.05) return false; break;
    case 'animated': if (item.kind !== 'animated') return false; break;
    case 'similar': if (!children(item).length) return false; break;
  }
  const query = opts.q.trim().toLowerCase();
  return !query || [
    item.url, item.page_url, item.page_title, item.page_domain, item.snippet, item.alt,
    item.listing_url, item.format, item.id, item.status, item.kind,
  ].some(text => text && text.toLowerCase().includes(query));
}

const SORTS = {
  newest: (a, b) => b.order - a.order,
  oldest: (a, b) => a.order - b.order,
  largest: (a, b) => b.width * b.height - a.width * a.height || a.order - b.order,
  filesize: (a, b) => b.bytes - a.bytes || a.order - b.order,
  similar: (a, b) => children(b).length - children(a).length || a.order - b.order,
};

function select(opts) {
  const base = opts.similar ? children(byId.get(opts.similar) || {}) : items;
  return base.filter(item => matches(item, opts)).sort(SORTS[opts.sort]);
}

const grid = $('grid');
const toolbar = $('toolbar');
const statusGroup = $('status');
const search = $('search');
const show = $('show');
const tagFilter = $('tag');
const similarFilter = $('similar-filter');
const sort = $('sort');
const count = $('count');
const more = $('more');
const moreButton = $('more-button');
const empty = $('empty');

let totals = {};
let statusButtons = [];

// Counts and status tabs; recomputed after an image is moved or deleted.
function refreshHeader() {
  const local = items.filter(item => item.path);
  totals = { all: local.length, keep: 0, review: 0, discard: 0 };
  for (const item of items) totals[item.status]++;
  const linked = local.filter(item => children(item).length).length;
  $('summary').textContent = [
    plural(local.length, 'image'),
    totals.review && `${totals.review.toLocaleString()} in review`,
    totals.discard && `${totals.discard.toLocaleString()} discarded`,
    linked && `${linked.toLocaleString()} with similar images`,
  ].filter(Boolean).join(' · ');
  statusButtons = Object.keys(STATUS_LABELS)
    .filter(status => status === 'all' || totals[status] || status === options.status)
    .map(status => {
      const button = element('button', { type: 'button' }, STATUS_LABELS[status],
        element('span', { className: 'count', textContent: totals[status].toLocaleString() }));
      button.dataset.status = status;
      button.setAttribute('aria-pressed', String(status === options.status));
      button.addEventListener('click', () => setOptions({ status }));
      return button;
    });
  statusGroup.replaceChildren(...statusButtons);
  statusGroup.hidden = statusButtons.length < 3;
}
refreshHeader();

// Offer only choices that can match something in this archive.
if (!items.some(item => item.path && item.kind === 'animated')) show.querySelector('[value="animated"]').remove();
if (!similar.size) {
  show.querySelector('[value="similar"]').remove();
  sort.querySelector('[value="similar"]').remove();
}
// Tags written by the AI, most used first.
const tagCounts = new Map();
for (const item of items) {
  if (!item.path) continue;
  for (const tag of tagsOf(item)) {
    const key = tag.toLowerCase();
    const entry = tagCounts.get(key) || { name: tag, count: 0 };
    entry.count++;
    tagCounts.set(key, entry);
  }
}
const allTags = [...tagCounts.values()].sort((a, b) => b.count - a.count || a.name.localeCompare(b.name));
for (const { name, count } of allTags) {
  tagFilter.append(element('option', { value: name, textContent: `${name} (${count.toLocaleString()})` }));
}
tagFilter.hidden = allTags.length === 0;
tagFilter.addEventListener('change', () => setOptions({ tag: tagFilter.value }));
toolbar.hidden = items.length === 0;

let searchTimer = 0;
search.addEventListener('input', () => {
  clearTimeout(searchTimer);
  searchTimer = setTimeout(() => setOptions({ q: search.value }), 150);
});
show.addEventListener('change', () => setOptions({ show: show.value }));
sort.addEventListener('change', () => setOptions({ sort: sort.value }));

function syncControls() {
  for (const button of statusButtons) {
    button.setAttribute('aria-pressed', String(button.dataset.status === options.status));
  }
  if (document.activeElement !== search) search.value = options.q;
  show.value = options.show;
  sort.value = options.sort;
  if (show.value !== options.show) show.value = 'all';
  if (sort.value !== options.sort) sort.value = DEFAULTS.sort;
  tagFilter.value = options.tag;
  if (tagFilter.value !== options.tag) tagFilter.value = '';
  const seed = options.similar && byId.get(options.similar);
  similarFilter.hidden = !seed;
  if (seed) {
    const thumb = $('similar-filter-thumb');
    if (thumb.getAttribute('src') !== seed.path) thumb.src = seed.path;
    $('similar-filter-label').textContent = `Similar to image ${seed.order + 1} · ${plural(children(seed).length, 'image')}`;
  }
}

// Show the similar images of one image as the grid; Back returns to the viewer.
function showSimilarGrid(item) {
  options = { ...DEFAULTS, sort: options.sort, similar: item.id };
  navigate(null, { push: true });
  refreshGrid();
  window.scrollTo(0, 0);
}

function setOptions(change) {
  options = { ...options, ...change };
  navigate(null);
  refreshGrid();
  window.scrollTo(0, 0);
}

// Live checkpoints while an archive run is still writing this file.
if (data.live && Date.now() / 1000 - data.generated < 900) {
  $('live-text').textContent = `Archiving · updated ${new Date(data.generated * 1000).toLocaleTimeString()}`;
  $('live').hidden = false;
  $('reload').addEventListener('click', () => location.reload());
}

$('similar-filter-clear').addEventListener('click', () => setOptions({ similar: '' }));
$('similar-filter-open').addEventListener('click', () => {
  if (byId.has(options.similar)) navigate({ image: options.similar, via: [] }, { push: true });
});
