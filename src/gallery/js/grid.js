// The justified image grid, rendered in batches.
let list = [];
let shown = 0;
let lastWidth = 0;

function tile(item) {
  const li = element('li', { className: 'tile' });
  li.dataset.id = item.id;
  li.style.setProperty('--ratio', item.ratio.toFixed(4));
  if (!item.path) {
    li.append(element('div', { className: 'tile-missing' },
      element('span', { textContent: 'Not kept' }),
      element('span', { textContent: `${item.width} × ${item.height} · ${item.format}` })));
    return li;
  }
  const link = element('a', { href: item.path, title: [item.ai?.title || item.page_title, `${item.width} × ${item.height} · ${item.format}`].filter(Boolean).join('\n') },
    element('img', {
      src: item.path, width: item.width, height: item.height, loading: 'lazy', decoding: 'async',
      alt: label(item),
    }));
  li.append(link, element('span', { className: 'dims', textContent: `${item.width}×${item.height}`, ariaHidden: 'true' }));
  const related = children(item).length;
  if (related) {
    li.append(element('span', {
      className: 'badge badge-similar', title: plural(related, 'similar image'),
    }, svg(STACK), String(related)));
  }
  if (item.status !== 'keep') {
    const badge = element('span', { className: 'badge badge-status', textContent: STATUS_LABELS[item.status] });
    badge.dataset.status = item.status;
    li.append(badge);
  }
  return li;
}

function refreshGrid(minimum = PAGE) {
  syncControls();
  list = select(options);
  shown = 0;
  grid.replaceChildren();
  appendTiles(minimum);
  const filtered = list.length !== totals[options.status];
  count.textContent = options.similar ? '' : filtered ? `${list.length.toLocaleString()} of ${totals[options.status].toLocaleString()}` : '';
  empty.hidden = list.length !== 0;
  empty.textContent = items.length ? 'No images match these filters.'
    : 'No images yet. Refresh this page while the archive is running.';
}

function appendTiles(n) {
  const end = Math.min(list.length, shown + n);
  const fragment = document.createDocumentFragment();
  for (let i = shown; i < end; i++) fragment.append(tile(list[i]));
  grid.append(fragment);
  shown = end;
  more.hidden = shown >= list.length;
  moreButton.textContent = `Show more · ${(list.length - shown).toLocaleString()} left`;
  lastWidth = 0;
  layout();
}

// Justified rows: fill each row edge to edge near a target height.
function layout() {
  const width = Math.floor(grid.getBoundingClientRect().width);
  if (!width || width === lastWidth) return;
  lastWidth = width;
  const tiles = [...grid.children];
  const gap = parseFloat(getComputedStyle(grid).columnGap) || 0;
  const target = Math.max(140, Math.min(260, width * 0.17));
  let start = 0;
  let sum = 0;
  const row = (end, justify) => {
    const space = width - gap * (end - start - 1);
    const height = justify ? space / sum : Math.min(target, space / sum);
    let x = 0;
    let used = 0;
    for (let i = start; i < end; i++) {
      x += height * list[i].ratio;
      const edge = justify && i === end - 1 ? space : Math.floor(x);
      tiles[i].style.setProperty('--w', `${edge - used}px`);
      tiles[i].style.setProperty('--h', `${height}px`);
      used = edge;
    }
    start = end;
    sum = 0;
  };
  for (let i = 0; i < tiles.length; i++) {
    sum += list[i].ratio;
    if ((width - gap * (i - start)) / sum <= target) row(i + 1, true);
  }
  if (sum) {
    const ideal = (width - gap * (tiles.length - start - 1)) / sum;
    row(tiles.length, ideal <= target * 1.15 && shown < list.length);
  }
}

if (typeof ResizeObserver === 'function') new ResizeObserver(layout).observe(grid);
else window.addEventListener('resize', layout);
moreButton.addEventListener('click', () => appendTiles(PAGE));
if (typeof IntersectionObserver === 'function') {
  new IntersectionObserver(entries => {
    if (entries.some(entry => entry.isIntersecting) && shown < list.length) appendTiles(PAGE);
  }, { rootMargin: '1200px 0px' }).observe(more);
}

grid.addEventListener('click', event => {
  if (event.defaultPrevented || event.button !== 0 || event.metaKey || event.ctrlKey ||
      event.shiftKey || event.altKey) return;
  const li = event.target.closest('.tile');
  const item = li && byId.get(li.dataset.id);
  if (!item || !event.target.closest('a') || typeof viewer.showModal !== 'function') return;
  event.preventDefault();
  navigate({ image: item.id, via: [] }, { push: true });
});

function revealTile(item) {
  const index = list.indexOf(item);
  if (index < 0) return;
  if (index >= shown) appendTiles(index - shown + PAGE);
  const li = grid.children[index];
  li?.scrollIntoView({ block: 'nearest' });
  li?.querySelector('a')?.focus({ preventScroll: true });
}
