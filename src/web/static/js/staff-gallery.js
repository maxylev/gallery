// Staff tools on gallery pages, image pages and the in-page viewer: editing, selection,
// bulk move/delete, collecting more, similar images, export and AI text.
import { api, confirmAction, data, el, enc, fail, field, L, splitTags, toast, href } from "./staff-core.js";
import { collectMore, findSimilar, moveTo, searchByImage } from "./staff-dialogs.js";

const button = (label, onclick, extra) => el("button", { type: "button", className: "staff-button" + (extra ? " " + extra : ""), text: label, onclick });

function reload() {
  location.reload();
}

// ----- editing forms ---------------------------------------------------------------------

function galleryForm(page, done) {
  const g = page.gallery;
  const title = field(L("js.title"), { type: "text", value: g.title, maxlength: 200, required: true });
  const description = field(L("js.description"), { rows: 4, maxlength: 4000 }, el("textarea", { rows: 4, maxlength: 4000, value: g.description || "" }));
  const slug = field(L("js.slug"), { type: "text", value: g.slug, maxlength: 80, autocomplete: "off", spellcheck: false });
  const tags = field(L("js.tags"), { type: "text", value: g.tags.join(", "), maxlength: 1200, autocomplete: "off" });
  const status = field(L("js.status"), {}, el("select", {},
    el("option", { value: "public", text: L("js.status_public"), selected: g.status === "public" }),
    el("option", { value: "hidden", text: L("js.status_hidden"), selected: g.status === "hidden" })));
  const error = el("p", { className: "form-error", role: "alert", hidden: true });
  const form = el("form", { className: "staff-form staff-inline", noValidate: true }, title.node, description.node, slug.node, tags.node, status.node, error,
    el("div", { className: "staff-actions-row" },
      button(L("js.cancel"), done),
      el("button", { type: "submit", className: "staff-button staff-primary", text: L("js.save") })));
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    const body = {
      title: title.input.value.trim(),
      description: description.input.value.trim(),
      tags: splitTags(tags.input.value),
      status: status.input.value,
    };
    if (slug.input.value.trim() !== g.slug) body.slug = slug.input.value.trim();
    try {
      const result = await api("PATCH", "/galleries/" + enc(g.slug), body);
      location.href = href(result.gallery.path);
    } catch (problem) {
      error.textContent = problem.message;
      error.hidden = false;
    }
  });
  return form;
}

function itemForm(slug, key, item, done, after) {
  const title = field(L("js.title"), { type: "text", value: item.title || "", maxlength: 200 });
  const alt = field(L("js.alt"), { type: "text", value: item.alt || "", maxlength: 400 });
  const description = field(L("js.description"), {}, el("textarea", { rows: 4, maxlength: 4000, value: item.description || "" }));
  const tags = field(L("js.tags"), { type: "text", value: (item.tags || []).join(", "), maxlength: 1200, autocomplete: "off" });
  const status = field(L("js.visibility"), {}, el("select", {},
    el("option", { value: "keep", text: L("js.visible"), selected: !item.review }),
    el("option", { value: "review", text: L("js.in_review"), selected: !!item.review })));
  const error = el("p", { className: "form-error", role: "alert", hidden: true });
  const caps = item.caps || {};
  const form = el("form", { className: "staff-form staff-inline", noValidate: true }, title.node, alt.node, description.node, tags.node, caps.move ? status.node : null, error,
    el("div", { className: "staff-actions-row" },
      button(L("js.cancel"), done),
      el("button", { type: "submit", className: "staff-button staff-primary", text: L("js.save") })));
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    const blank = (text) => (text.trim() ? text.trim() : null);
    const body = {
      title: blank(title.input.value),
      alt: blank(alt.input.value),
      description: blank(description.input.value),
      tags: splitTags(tags.input.value),
    };
    if (caps.move && (status.input.value === "review") !== !!item.review) body.status = status.input.value;
    try {
      await api("PATCH", "/galleries/" + enc(slug) + "/items/" + enc(key), body);
      after(body);
    } catch (problem) {
      error.textContent = problem.message;
      error.hidden = false;
    }
  });
  return form;
}

async function runAction(promise, message) {
  try {
    await promise;
    if (message) toast(message);
    return true;
  } catch (error) {
    fail(error);
    return false;
  }
}

// What the item actions do, shared by the image page and the viewer.
function itemButtons(slug, key, item, onDeleted, onEdit) {
  const caps = item.caps || {};
  const out = [];
  const base = "/galleries/" + enc(slug) + "/items/" + enc(key);
  if (caps.edit && onEdit) out.push(button(L("js.edit"), onEdit));
  if (caps.move) {
    out.push(button(item.review ? L("js.make_visible") : L("js.send_to_review"), async () => {
      if (await runAction(api("PATCH", base, { status: item.review ? "keep" : "review" }))) reload();
    }));
    out.push(button(L("js.move"), () => moveTo(1, async (target) => {
      await api("POST", "/galleries/" + enc(slug) + "/items/bulk", { keys: [key], action: "move", to_gallery: target });
      onDeleted(L("js.moved"));
    })));
  }
  if (caps.collect) out.push(button(L("js.find_similar"), () => findSimilar(slug, key)));
  if (caps.enrich) {
    out.push(button(L("js.enrich"), async () => {
      if (await runAction(api("POST", base + "/enrich"), L("js.job_started"))) document.dispatchEvent(new CustomEvent("staff:job"));
    }));
  }
  if (caps.delete) {
    out.push(button(L("js.delete"), async () => {
      if (!(await confirmAction(L("js.delete_image_confirm"), L("js.delete")))) return;
      if (await runAction(api("DELETE", base))) onDeleted(L("js.deleted"));
    }, "staff-danger"));
  }
  return out;
}

// ----- image page ----------------------------------------------------------------------------

export function initImage(page) {
  const root = document.querySelector("[data-staff-image]");
  if (!root || !page.item) return;
  const slug = page.gallery.slug;
  const key = page.item.key;
  const item = page.item;
  const show = () => {
    const buttons = itemButtons(slug, key, item,
      () => { location.href = href(page.gallery.path); },
      () => root.replaceChildren(itemForm(slug, key, item, show, () => { location.href = location.pathname; })));
    const badge = item.review ? el("span", { className: "staff-badge", text: L("js.in_review") }) : null;
    root.replaceChildren(badge, el("div", { className: "staff-actions-row" }, buttons));
  };
  show();
}

// ----- gallery page --------------------------------------------------------------------------

export function initGallery(page) {
  const root = document.querySelector("[data-staff-gallery]");
  if (!root || !page.gallery) return;
  const g = page.gallery;
  const caps = page.caps || {};
  const selected = new Set();
  let selecting = false;
  const grid = document.querySelector(".gallery .grid");
  const head = document.querySelector(".gallery .page-head");

  // Review / All filter with counts.
  const filter = el("nav", { className: "staff-filter", "aria-label": L("js.filter") });
  const link = (show, label, count) => {
    const query = show === "all" ? "" : "?show=" + show;
    return el("a", { href: location.pathname + query, className: "staff-chip" + (page.show === show ? " current" : ""), "aria-current": page.show === show ? "page" : null },
      label + " ", el("span", { className: "staff-count", text: String(count) }));
  };
  filter.append(link("all", L("js.all"), page.public_count + page.review_count),
    link("public", L("js.visible"), page.public_count),
    link("review", L("js.in_review"), page.review_count));

  const bar = el("div", { className: "staff-actions-row" });
  const bulk = el("div", { className: "staff-bulk", hidden: true });
  root.append(filter, bar, bulk);

  function refreshBulk() {
    bulk.hidden = selected.size === 0;
    bulk.replaceChildren();
    if (!selected.size) return;
    const keys = () => [...selected];
    const send = (body, message) => runAction(api("POST", "/galleries/" + enc(g.slug) + "/items/bulk", { keys: keys(), ...body }), message).then((ok) => ok && reload());
    bulk.append(el("span", { className: "staff-bulk-count", text: L("js.selected", { count: selected.size }) }));
    if (caps.move) {
      bulk.append(button(L("js.move"), () => moveTo(selected.size, async (target) => {
        await api("POST", "/galleries/" + enc(g.slug) + "/items/bulk", { keys: keys(), action: "move", to_gallery: target });
        reload();
      })));
      bulk.append(button(L("js.make_visible"), () => send({ action: "keep" })));
      bulk.append(button(L("js.send_to_review"), () => send({ action: "review" })));
    }
    if (caps.edit && selected.size === 1) {
      bulk.append(button(L("js.set_cover"), async () => {
        if (await runAction(api("PATCH", "/galleries/" + enc(g.slug), { cover: keys()[0] }), L("js.saved"))) reload();
      }));
    }
    if (caps.delete) {
      bulk.append(button(L("js.delete"), async () => {
        if (await confirmAction(L("js.delete_images_confirm", { count: selected.size }), L("js.delete"))) send({ action: "delete" });
      }, "staff-danger"));
    }
    bulk.append(button(L("js.clear"), () => { selected.clear(); decorate(); refreshBulk(); }));
  }

  // Review badges and selection boxes on the tiles.
  function decorate() {
    if (!grid) return;
    for (const tile of grid.querySelectorAll(".tile")) {
      const anchor = tile.querySelector("a[data-key]");
      if (!anchor) continue;
      const key = anchor.dataset.key;
      const info = page.items[key];
      tile.classList.toggle("selected", selected.has(key));
      let badge = tile.querySelector(".staff-badge");
      if (info && info.review && !badge) tile.append(el("span", { className: "staff-badge", text: L("js.in_review") }));
      let box = tile.querySelector(".staff-select");
      if (selecting && !box) {
        box = el("input", { type: "checkbox", className: "staff-select", "aria-label": L("js.select_image") });
        box.addEventListener("change", () => {
          if (box.checked) selected.add(key); else selected.delete(key);
          tile.classList.toggle("selected", box.checked);
          refreshBulk();
        });
        tile.append(box);
      } else if (!selecting && box) box.remove();
      if (box) box.checked = selected.has(key);
    }
  }

  // In selection mode a click on a picture selects it instead of opening the viewer.
  const viewerRoot = document.querySelector("[data-viewer]");
  if (viewerRoot) {
    viewerRoot.addEventListener("click", (event) => {
      if (!selecting) return;
      const anchor = event.target.closest("a[data-key]");
      if (!anchor) return;
      event.preventDefault();
      event.stopImmediatePropagation();
      const key = anchor.dataset.key;
      if (selected.has(key)) selected.delete(key); else selected.add(key);
      decorate();
      refreshBulk();
    }, true);
  }

  const selectButton = caps.move || caps.delete || caps.edit ? button(L("js.select"), () => {
    selecting = !selecting;
    selectButton.textContent = selecting ? L("js.done_selecting") : L("js.select");
    selectButton.classList.toggle("staff-primary", selecting);
    if (!selecting) selected.clear();
    decorate();
    refreshBulk();
  }) : null;

  const editButton = caps.edit ? button(L("js.edit"), () => {
    const original = [...head.children];
    const restore = () => head.replaceChildren(...original);
    head.replaceChildren(galleryForm(page, restore));
  }) : null;

  bar.append(editButton, selectButton);
  if (caps.collect) bar.append(button(L("js.collect_more"), () => collectMore(g.slug)));
  if (caps.upload) bar.append(button(L("js.search_image"), () => searchByImage(g.slug)));
  if (caps.export) bar.append(el("a", { className: "staff-button", href: data.api + "/galleries/" + enc(g.slug) + "/export", download: g.slug + ".json", text: L("js.download_json") }));
  if (caps.enrich) {
    bar.append(button(L("js.enrich"), async () => {
      if (await runAction(api("POST", "/galleries/" + enc(g.slug) + "/enrich"), L("js.job_started"))) document.dispatchEvent(new CustomEvent("staff:job"));
    }));
  }
  if (caps.delete) {
    bar.append(button(L("js.delete_gallery"), async () => {
      if (!(await confirmAction(L("js.delete_gallery_confirm", { title: g.title }), L("js.delete")))) return;
      if (await runAction(api("DELETE", "/galleries/" + enc(g.slug)))) location.href = href("/galleries");
    }, "staff-danger"));
  }
  decorate();
  initViewerTools(page);
}

// ----- the viewer overlay --------------------------------------------------------------------

function initViewerTools(page) {
  const g = page.gallery;
  let toolbar = null;
  let item = null;
  const render = () => {
    if (!toolbar || !item) return;
    toolbar.replaceChildren(...itemButtons(g.slug, item.key, item,
      () => { location.href = href(g.path); },
      () => {
        const open = item;
        if (!page.items[open.key]) {
          // Not on this page: edit on its own page, where the stored values are known.
          location.href = href(open.path);
          return;
        }
        const dialog = el("dialog", { className: "staff-dialog" });
        const close = () => { dialog.close(); dialog.remove(); };
        dialog.append(itemForm(g.slug, open.key, open, close, reload));
        document.body.append(dialog);
        dialog.showModal();
      }));
  };
  document.addEventListener("viewer:show", async (event) => {
    const overlay = document.querySelector(".viewer");
    if (!overlay) return;
    if (!toolbar) {
      toolbar = el("div", { className: "staff-viewer-tools" });
      overlay.querySelector(".viewer-bar").insertBefore(toolbar, overlay.querySelector(".viewer-close"));
    }
    const { key, data: shown } = event.detail;
    const known = page.items[key];
    item = known
      ? { key, ...known, path: shown.item.path }
      : {
        key,
        review: false,
        path: shown.item.path,
        caps: { ...page.caps },
      };
    render();
  });
  document.addEventListener("viewer:hide", () => {
    item = null;
    if (toolbar) toolbar.replaceChildren();
  });
}
