// Archive data embedded by the Rust renderer.
const data = JSON.parse($('archive-data').textContent);
const ID = /^[0-9a-f]{64}$/;
const PAGE = 200;
const STRIP_WINDOW = 160;
// The search text of the archive: the fallback title and alt text of an image.
const QUERY = data.query || '';
const STATUS_LABELS = { all: 'All', keep: 'Kept', review: 'In review', discard: 'Discarded' };

const prepare = (item, order) => ({
  ...item,
  order,
  ratio: Math.max(0.35, Math.min(3.5, item.width / Math.max(1, item.height) || 1)),
});
const items = data.items.map(prepare);
const byId = new Map();
const similar = new Map();

function reindex(links) {
  byId.clear();
  for (const item of items) if (item.path) byId.set(item.id, item);
  similar.clear();
  for (const [seed, ids] of Object.entries(links || {})) {
    const related = ids.map(id => byId.get(id)).filter(Boolean);
    if (byId.has(seed) && related.length) similar.set(seed, related);
  }
}
reindex(data.similar);

const children = item => similar.get(item.id) || [];
// Images whose similar results include this one.
const seedsOf = item => [...similar]
  .filter(([, related]) => related.includes(item))
  .map(([seed]) => byId.get(seed))
  .filter(Boolean);

const STACK = '<rect x="4" y="8" width="12" height="12" rx="2"/><path d="M8 4h10a2 2 0 0 1 2 2v10"/>';

// What an image is called: AI text when the archive has it, else the page's alt
// text or title, else the search text.
const label = item => item.ai?.alt || item.alt || item.page_title || QUERY || `Image ${item.order + 1}`;
const heading = item => item.ai?.title || item.page_title || QUERY || `Image ${item.order + 1}`;
const tagsOf = item => item.ai?.tags || [];
