// Image viewer: opens an image of the gallery in an overlay and keeps the
// address bar on the real image URL (history.pushState), so every state is shareable.
// Content comes from the JSON API; without JavaScript the tiles are plain links.

export function init() {
  const root = document.querySelector("[data-viewer]");
  if (!root) return;
  const prefix = root.dataset.prefix || "";
  const api = root.dataset.api;
  const galleryPath = root.dataset.gallery;
  const text = document.body.dataset;
  const cache = new Map();
  let overlay = null;
  let current = null; // { key, data }
  let opener = null;
  const origin = location.pathname + location.search;

  function build() {
    overlay = document.createElement("div");
    overlay.className = "viewer";
    overlay.hidden = true;
    overlay.setAttribute("role", "dialog");
    overlay.setAttribute("aria-modal", "true");
    overlay.innerHTML =
      '<div class="viewer-bar"><h2 class="viewer-title"></h2><button type="button" class="viewer-close"></button></div>' +
      '<div class="viewer-stage"><button type="button" class="viewer-prev"><span aria-hidden="true">←</span></button>' +
      '<img alt=""><span class="viewer-status" role="status"></span>' +
      '<button type="button" class="viewer-next"><span aria-hidden="true">→</span></button></div>';
    document.body.appendChild(overlay);
    const close = overlay.querySelector(".viewer-close");
    close.textContent = "×";
    close.setAttribute("aria-label", text.lClose || "Close");
    overlay.querySelector(".viewer-prev").setAttribute("aria-label", text.lPrev || "Previous");
    overlay.querySelector(".viewer-next").setAttribute("aria-label", text.lNext || "Next");
    close.addEventListener("click", () => history.back());
    overlay.querySelector(".viewer-prev").addEventListener("click", () => go("prev"));
    overlay.querySelector(".viewer-next").addEventListener("click", () => go("next"));
    overlay.addEventListener("click", (event) => {
      if (event.target === overlay || event.target.classList.contains("viewer-stage")) history.back();
    });
  }

  async function load(key) {
    if (cache.has(key)) return cache.get(key);
    const response = await fetch(api + encodeURIComponent(key), { headers: { Accept: "application/json" } });
    if (!response.ok) throw new Error("HTTP " + response.status);
    const data = await response.json();
    cache.set(key, data);
    return data;
  }

  function preload(neighbor) {
    if (neighbor) load(neighbor.key).then((d) => { new Image().src = d.item.thumb.large; }).catch(() => {});
  }

  // mode: "push" opens the viewer (a new history entry), "replace" moves between
  // images while it is open (so one Escape or back closes it), "none" is popstate.
  async function show(key, mode) {
    if (!overlay) build();
    const status = overlay.querySelector(".viewer-status");
    overlay.hidden = false;
    document.body.classList.add("viewer-open");
    status.textContent = text.lLoading || "";
    let data;
    try {
      data = await load(key);
    } catch (error) {
      status.textContent = text.lError || "";
      return;
    }
    current = { key, data };
    status.textContent = "";
    const item = data.item;
    const image = overlay.querySelector("img");
    image.alt = item.alt;
    image.width = item.width;
    image.height = item.height;
    image.srcset = item.srcset;
    image.sizes = "100vw";
    image.src = item.original.path;
    const title = overlay.querySelector(".viewer-title");
    title.textContent = "";
    const link = document.createElement("a");
    link.href = prefix + item.path;
    link.textContent = item.title;
    title.appendChild(link);
    overlay.setAttribute("aria-label", item.title);
    overlay.querySelector(".viewer-prev").hidden = !data.prev;
    overlay.querySelector(".viewer-next").hidden = !data.next;
    document.title = item.title;
    if (mode === "push") history.pushState({ viewer: key }, "", prefix + item.path);
    else if (mode === "replace") history.replaceState({ viewer: key }, "", prefix + item.path);
    overlay.querySelector(".viewer-close").focus();
    document.dispatchEvent(new CustomEvent("viewer:show", { detail: { key, data } }));
    preload(data.prev);
    preload(data.next);
    // Count the view of the image that is now on screen.
    if (navigator.sendBeacon) navigator.sendBeacon("/v", "i:" + item.id);
  }

  function hide() {
    if (overlay) overlay.hidden = true;
    document.body.classList.remove("viewer-open");
    current = null;
    document.dispatchEvent(new CustomEvent("viewer:hide"));
    if (opener) opener.focus();
  }

  function go(direction) {
    if (!current) return;
    const neighbor = current.data[direction];
    if (neighbor) show(neighbor.key, "replace");
  }

  root.addEventListener("click", (event) => {
    if (event.defaultPrevented || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    const anchor = event.target.closest("a[data-key]");
    if (!anchor || !root.contains(anchor)) return;
    event.preventDefault();
    opener = anchor;
    show(anchor.dataset.key, "push");
  });

  document.addEventListener("keydown", (event) => {
    if (!current) return;
    // Typing in a field (or a dialog opened over the viewer) is not navigation.
    if (event.target.closest && event.target.closest("input, textarea, select, dialog")) return;
    if (event.key === "Escape") { event.preventDefault(); history.back(); }
    else if (event.key === "ArrowLeft") { event.preventDefault(); go(document.documentElement.dir === "rtl" ? "next" : "prev"); }
    else if (event.key === "ArrowRight") { event.preventDefault(); go(document.documentElement.dir === "rtl" ? "prev" : "next"); }
  });

  const galleryTitle = document.title;
  window.addEventListener("popstate", (event) => {
    const key = event.state && event.state.viewer;
    if (key) show(key, "none");
    else { hide(); document.title = galleryTitle; }
  });
  // The page itself is the first history state.
  history.replaceState(history.state, "", origin);
}
