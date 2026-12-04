// The full-screen viewer: nested similar-image levels, thumbnail strip, info panel.
// It is read-only; finding more similar images is a command-line job.
const viewer = $('viewer');
const photo = $('photo');
const photoFrame = $('photo-frame');
const stage = photoFrame.parentElement;
// Small images may be enlarged up to this factor; larger ones only shrink.
const MAX_UPSCALE = 2;
const trail = $('trail');
const position = $('position');
const close = $('close');
const prev = $('prev');
const next = $('next');
const up = $('up');
const down = $('down');
const downLabel = $('down-label');
const gridSimilar = $('grid-similar');
const strip = $('strip');
const panel = $('panel');
const info = $('info');
const copy = $('copy');
const download = $('download');
const source = $('source');
const toast = $('toast');
const origin = $('origin');
const originThumb = $('origin-thumb');
const originLabel = $('origin-label');
let levels = [];
let stripState = { level: null, start: 0, end: 0, buttons: [] };
let toastTimer = 0;
let zoomPointer = null;

if (location.protocol === 'file:') {
  // Some browsers ignore `download` for local files; a new tab lets the user save it.
  download.target = '_blank';
  download.rel = 'noopener';
}

const level = () => levels[levels.length - 1];
const current = () => level().items[level().index];
const via = () => levels.slice(1).map(entry => entry.parent.id);

function render(smooth = false) {
  const { items: entries, index } = level();
  const item = current();
  const depth = levels.length - 1;
  if (photo.getAttribute('src') !== item.path) {
    photoFrame.classList.remove('zoomed');
    photo.src = item.path;
  }
  photo.alt = `${label(item)}, ${item.width} × ${item.height} ${item.format}`;
  position.textContent = `${(index + 1).toLocaleString()} / ${entries.length.toLocaleString()}`;
  prev.disabled = next.disabled = entries.length < 2;
  download.href = item.path;
  download.setAttribute('download', item.path.split('/').pop());
  // The real web page that shows the image, not the Yandex results page.
  source.hidden = !isWeb(item.page_url);
  if (!source.hidden) source.href = item.page_url;
  copy.hidden = !item.command;
  const seed = levels.length > 1 ? level().parent : seedsOf(item)[0];
  origin.hidden = !seed;
  if (seed) {
    if (originThumb.getAttribute('src') !== seed.path) originThumb.src = seed.path;
    originLabel.textContent = `Image ${seed.order + 1}`;
    origin.title = `Open the original image (image ${seed.order + 1})`;
  }
  up.hidden = depth === 0;
  const related = children(item).length;
  down.hidden = !related;
  downLabel.textContent = plural(related, 'similar image');
  gridSimilar.hidden = !related;
  renderTrail(depth);
  renderStrip(smooth);
  if (!panel.hidden) fillPanel(item);
  hideToast();
  for (const offset of [1, -1]) {
    const neighbor = entries[(index + offset + entries.length) % entries.length];
    if (neighbor !== item) new Image().src = neighbor.path;
  }
}

// Fit the photo inside the stage: never cropped, aspect ratio kept.
function fitPhoto() {
  const { naturalWidth: width, naturalHeight: height } = photo;
  if (!width || !height || !viewer.open) return;
  const style = getComputedStyle(stage);
  const availableWidth = stage.clientWidth - parseFloat(style.paddingLeft) - parseFloat(style.paddingRight);
  const availableHeight = stage.clientHeight - parseFloat(style.paddingTop) - parseFloat(style.paddingBottom);
  const scale = Math.min(availableWidth / width, availableHeight / height, MAX_UPSCALE);
  if (!(scale > 0)) return;
  photoFrame.style.width = `${width * scale}px`;
  photoFrame.style.height = `${height * scale}px`;
  updateZoom();
}

// The viewer already displays the original file. Show it at native size
// inside the fitted frame, mapping each pointer position to the same point
// in the image so the crop can reach all four edges.
function updateZoom() {
  if (zoomPointer && photo.complete && photo.naturalWidth && viewer.open) {
    const rect = photoFrame.getBoundingClientRect();
    const x = (zoomPointer.x - rect.left) / rect.width;
    const y = (zoomPointer.y - rect.top) / rect.height;
    const scale = Math.max(photo.naturalWidth / rect.width, photo.naturalHeight / rect.height);
    if (scale > 1 && x >= 0 && x <= 1 && y >= 0 && y <= 1) {
      photo.style.setProperty('--zoom-scale', scale);
      photo.style.transformOrigin = `${x * 100}% ${y * 100}%`;
      photoFrame.classList.add('zoomed');
      return;
    }
  }
  photoFrame.classList.remove('zoomed');
}

function trackZoom(event) {
  if (event.pointerType === 'touch' || (event.pointerType === 'pen' && event.buttons)) return;
  zoomPointer = { x: event.clientX, y: event.clientY };
  updateZoom();
}

function clearZoom() {
  zoomPointer = null;
  photoFrame.classList.remove('zoomed');
}

photoFrame.addEventListener('pointerenter', trackZoom);
photoFrame.addEventListener('pointermove', trackZoom);
photoFrame.addEventListener('pointerleave', clearZoom);
photoFrame.addEventListener('pointercancel', clearZoom);
photo.addEventListener('load', fitPhoto);
if (typeof ResizeObserver === 'function') new ResizeObserver(fitPhoto).observe(stage);
else window.addEventListener('resize', fitPhoto);

function renderTrail(depth) {
  if (!depth) {
    trail.replaceChildren(element('span', {
      className: 'here',
      textContent: options.status === 'all' ? 'All images' : STATUS_LABELS[options.status],
    }));
    return;
  }
  const nodes = [];
  levels.slice(1).forEach((entry, k) => {
    if (k) nodes.push(element('span', { className: 'sep', textContent: '›', ariaHidden: 'true' }));
    const button = element('button', {
      type: 'button', title: 'Back to this image',
    }, element('img', { src: entry.parent.path, alt: '' }));
    button.setAttribute('aria-label', `Back to image ${entry.parent.order + 1}`);
    button.addEventListener('click', () => goToLevel(k));
    nodes.push(button);
  });
  nodes.push(element('span', { className: 'sep', textContent: '›', ariaHidden: 'true' }));
  nodes.push(element('span', { className: 'here', textContent: 'Similar images' }));
  trail.replaceChildren(...nodes);
}

// Large levels render a window of thumbnails around the active one.
function renderStrip(smooth = false) {
  const current = level();
  const { index, items: entries } = current;
  const margin = 20;
  if (stripState.level !== current || index < stripState.start + (stripState.start ? margin : 0) ||
      index >= stripState.end - (stripState.end < entries.length ? margin : 0)) {
    const start = Math.max(0, Math.min(index - STRIP_WINDOW / 2, entries.length - STRIP_WINDOW));
    const end = Math.min(entries.length, start + STRIP_WINDOW);
    const buttons = entries.slice(start, end).map((item, offset) => {
      const button = element('button', { type: 'button', className: 'thumb' },
        element('img', { src: item.path, alt: '', loading: 'lazy', decoding: 'async' }));
      button.setAttribute('aria-label', `Image ${start + offset + 1} of ${entries.length}`);
      const related = children(item).length;
      if (related) {
        button.append(element('span', { className: 'count', textContent: related > 99 ? '99+' : String(related) }));
        button.title = plural(related, 'similar image');
      }
      button.addEventListener('click', () => goTo(start + offset));
      return button;
    });
    strip.replaceChildren(...buttons);
    stripState = { level: current, start, end, buttons };
    smooth = false;
  }
  stripState.buttons.forEach((button, offset) => {
    if (stripState.start + offset === index) button.setAttribute('aria-current', 'true');
    else button.removeAttribute('aria-current');
  });
  const active = stripState.buttons[index - stripState.start];
  if (active) {
    const left = active.offsetLeft - (strip.clientWidth - active.offsetWidth) / 2;
    // Animate short hops only, so holding an arrow key never lags behind.
    const near = Math.abs(left - strip.scrollLeft) < strip.clientWidth;
    strip.scrollTo({
      left,
      behavior: smooth && near && !matchMedia('(prefers-reduced-motion: reduce)').matches ? 'smooth' : 'auto',
    });
  }
}

function goTo(index) {
  const entries = level().items;
  const target = entries[(index + entries.length) % entries.length];
  level().index = entries.indexOf(target);
  // Replace the entry directly so the strip can animate instead of rebuilding.
  const url = new URL(location.href);
  url.hash = hashFor({ image: target.id, via: via() });
  try {
    history.replaceState(history.state, '', url.href);
  } catch {
    location.replace(url.href);
    return;
  }
  render(true);
}

const move = step => goTo(level().index + step);

function goDown() {
  const item = current();
  const related = children(item);
  // Nothing archived to open: the panel explains how to search for more.
  if (!related.length) return;
  navigate({ image: related[0].id, via: [...via(), item.id] }, { push: true, down: true });
}

function goUp() {
  if (levels.length < 2) return;
  if (history.state?.gallery?.down) {
    history.back();
    return;
  }
  const chain = via();
  navigate({ image: chain.pop(), via: chain });
}

function goToLevel(k) {
  if (k === levels.length - 2) {
    goUp();
    return;
  }
  const chain = via();
  navigate({ image: chain[k], via: chain.slice(0, k) });
}

function closeViewer() {
  const depth = history.state?.gallery?.depth || 0;
  if (depth > 0) history.go(-depth);
  else navigate(null);
}

function closeDialog() {
  const item = levels[0]?.items[levels[0].index];
  clearZoom();
  viewer.close();
  photo.removeAttribute('src');
  strip.replaceChildren();
  stripState = { level: null, start: 0, end: 0, buttons: [] };
  levels = [];
  hideToast();
  if (item) revealTile(item);
}

function setPanel(open) {
  panel.hidden = !open;
  info.setAttribute('aria-pressed', String(open));
  if (open && levels.length) fillPanel(current());
}

function link(text) {
  return isWeb(text)
    ? element('a', { href: text, target: '_blank', rel: 'noopener noreferrer', textContent: text })
    : element('span', { textContent: text });
}

function fillPanel(item) {
  const status = element('span', { className: 'status-label', textContent: STATUS_LABELS[item.status] });
  status.dataset.status = item.status;
  const facts = [
    ['Status', status],
    ['Site', item.page_domain],
    ['Size', `${item.width} × ${item.height}`],
    ['Format', `${item.format.toUpperCase()} · ${item.kind}`],
    ['File', formatBytes(item.bytes)],
    ['Similar', children(item).length ? plural(children(item).length, 'image') : null],
    ['ID', element('code', { textContent: item.id, title: item.id })],
  ].filter(([, value]) => value != null && value !== '');
  const sections = [
    element('h2', { textContent: heading(item) }),
    element('dl', {}, ...facts.flatMap(([term, value]) => [element('dt', { textContent: term }), element('dd', {}, value)])),
  ];
  const text = (heading, value, node = element('span', { textContent: value })) => {
    if (value) sections.push(element('section', {}, element('h3', { textContent: heading }), node));
  };
  text('Description', item.ai?.description);
  if (tagsOf(item).length) {
    sections.push(element('section', {}, element('h3', { textContent: 'Tags' }),
      element('span', { className: 'tags' }, ...tagsOf(item).map(tag => {
        const chip = element('button', { type: 'button', className: 'chip', textContent: tag, title: `Show images tagged ${tag}` });
        chip.addEventListener('click', () => setOptions({ tag, status: 'all', show: 'all', similar: '' }));
        return chip;
      }))));
  }
  text('Text on the page', item.snippet);
  if (item.alt && item.alt !== item.page_title) text('Alt text', item.alt);
  if (item.ai?.alt && item.ai.alt !== item.alt) text('AI alt text', item.ai.alt);
  text('Source page', item.page_url, link(item.page_url || ''));
  text('Found on Yandex', item.listing_url, link(item.listing_url || ''));
  text('Original URL', item.url, link(item.url));
  if (item.notes.length) {
    sections.push(element('section', {}, element('h3', { textContent: 'Notes' }),
      element('ul', {}, ...item.notes.map(note => element('li', { textContent: note })))));
  }
  if (item.evaluation) {
    sections.push(element('section', {}, element('h3', { textContent: 'Evaluation' }),
      element('pre', { textContent: item.evaluation })));
  }
  if (item.command) {
    const button = element('button', { type: 'button', className: 'chip', textContent: 'Copy command' });
    button.addEventListener('click', () => copyCommand(item));
    sections.push(element('section', { className: 'command' },
      element('h3', { textContent: 'Find similar images' }),
      element('span', { className: 'muted', textContent: 'Run this in the archive folder, then refresh the page.' }),
      element('pre', { textContent: item.command }), button));
  }
  panel.replaceChildren(...sections);
}

function showToast(...nodes) {
  clearTimeout(toastTimer);
  toast.replaceChildren(...nodes);
  toast.hidden = false;
}

function hideToast() {
  clearTimeout(toastTimer);
  toast.hidden = true;
}

function legacyCopy(text) {
  const focused = document.activeElement;
  const field = element('textarea', { value: text, readOnly: true });
  field.style.cssText = 'position:fixed;opacity:0;pointer-events:none';
  viewer.append(field);
  field.select();
  try {
    return document.execCommand('copy');
  } catch {
    return false;
  } finally {
    field.remove();
    focused?.focus({ preventScroll: true });
  }
}

// Always copies the command for the image passed in, which is the one on screen.
async function copyCommand(item) {
  if (!item?.command) return;
  let copied = location.protocol === 'file:' && legacyCopy(item.command);
  if (!copied && navigator.clipboard?.writeText) {
    try {
      await navigator.clipboard.writeText(item.command);
      copied = true;
    } catch {
      // Clipboard permission can be missing even when the API exists.
    }
  }
  if (!copied && location.protocol !== 'file:') copied = legacyCopy(item.command);
  if (!viewer.open) return;
  if (copied) {
    showToast(element('span', {
      textContent: `Copied the similar-images command for image ${short(item.id)}. Run it in the archive folder.`,
    }));
    toastTimer = setTimeout(hideToast, 4000);
  } else {
    const field = element('input', { value: item.command, readOnly: true, ariaLabel: 'Similar-images command' });
    showToast(element('span', { textContent: 'Copy this command and run it in the archive folder:' }), field);
    field.focus();
    field.select();
  }
}


origin.addEventListener('click', () => {
  const seed = levels.length > 1 ? level().parent : seedsOf(current())[0];
  if (!seed) return;
  if (levels.length > 1) goUp();
  else navigate({ image: seed.id, via: [] }, { push: true });
});

// A click on the empty area around the photo closes the viewer.
viewer.addEventListener('click', event => {
  if (event.target.matches('.stage, .viewer-body')) closeViewer();
});

copy.addEventListener('click', () => copyCommand(current()));
info.addEventListener('click', () => setPanel(panel.hidden));
close.addEventListener('click', closeViewer);
prev.addEventListener('click', () => move(-1));
next.addEventListener('click', () => move(1));
up.addEventListener('click', goUp);
gridSimilar.addEventListener('click', () => showSimilarGrid(current()));
down.addEventListener('click', goDown);
photo.addEventListener('dblclick', () => setPanel(panel.hidden));

viewer.addEventListener('cancel', event => {
  event.preventDefault();
  if (!toast.hidden) hideToast();
  else if (!panel.hidden) setPanel(false);
  else if (levels.length > 1) goUp();
  else closeViewer();
});

// Listen on the document: focus can land on <body> after a button is removed or hidden.
document.addEventListener('keydown', event => {
  if (!viewer.open || event.defaultPrevented || event.metaKey || event.ctrlKey || event.altKey || !levels.length ||
      event.target.matches('input, textarea, select')) return;
  const actions = {
    ArrowLeft: () => move(-1),
    ArrowRight: () => move(1),
    ArrowDown: goDown,
    ArrowUp: goUp,
    Home: () => goTo(0),
    End: () => goTo(level().items.length - 1),
    i: () => setPanel(panel.hidden),
    I: () => setPanel(panel.hidden),
  };
  const action = actions[event.key];
  if (!action || (event.shiftKey && event.key.startsWith('Arrow'))) return;
  event.preventDefault();
  // After a click on a toolbar button, navigating by keyboard would otherwise
  // light up that button's focus ring.
  if (event.key.startsWith('Arrow') && document.activeElement?.closest('.viewer-bar, .foot-row, .stage')) {
    viewer.focus({ preventScroll: true });
  }
  action();
});

// Horizontal swipes browse on touch screens.
let touch = null;
photo.addEventListener('pointerdown', event => {
  if (event.pointerType !== 'mouse') {
    clearZoom();
    touch = { x: event.clientX, y: event.clientY };
  }
});
photo.addEventListener('pointerup', event => {
  if (!touch) return;
  const dx = event.clientX - touch.x;
  const dy = event.clientY - touch.y;
  touch = null;
  if (Math.abs(dx) > 50 && Math.abs(dx) > Math.abs(dy) * 1.5) move(dx < 0 ? 1 : -1);
});
