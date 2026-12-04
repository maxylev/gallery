// Dialogs: new gallery, search by image (choose, drop, paste or web address), collect more, move.
import { api, can, data, el, enc, field, formatBytes, L, sheet, splitTags, toast, href } from "./staff-core.js";

const TYPES = ["image/jpeg", "image/png", "image/gif", "image/webp", "image/bmp"];
const SETTINGS = "yandex-site:staff-settings";

function saved() {
  try {
    return JSON.parse(localStorage.getItem(SETTINGS)) || {};
  } catch (error) {
    return {};
  }
}

function remember(values) {
  try {
    localStorage.setItem(SETTINGS, JSON.stringify(values));
  } catch (error) {
    /* private mode: nothing to remember */
  }
}

function whole(input, name, min, max) {
  const text = input.value.trim();
  if (!text) return undefined;
  const n = Number(text);
  if (!Number.isInteger(n) || n < min || n > max) throw new Error(L("js.bad_number", { name, min, max }));
  return n;
}

function started(result, go) {
  document.dispatchEvent(new CustomEvent("staff:job"));
  toast(L("js.job_started"));
  if (go && result.gallery) location.href = href(result.gallery.path);
}

function numberFields() {
  const old = saved();
  const pages = field(L("js.pages"), { type: "number", min: 1, max: 1000, step: 1, inputmode: "numeric", value: old.max_pages || "" });
  const limit = field(L("js.limit"), { type: "number", min: 1, max: 100000, step: 1, inputmode: "numeric", value: old.limit || "" });
  return { pages, limit };
}

export function newGallery() {
  const input = field(L("js.query"), { type: "text", maxlength: 2000, autocomplete: "off", spellcheck: false, required: true });
  const title = field(L("js.title_optional"), { type: "text", maxlength: 200, autocomplete: "off" });
  const tags = field(L("js.tags_optional"), { type: "text", maxlength: 600, autocomplete: "off" });
  const status = field(L("js.status"), {}, el("select", {}, el("option", { value: "public", text: L("js.status_public") }), el("option", { value: "hidden", text: L("js.status_hidden") })));
  const { pages, limit } = numberFields();
  sheet({
    title: L("js.new_gallery"),
    intro: L("js.new_gallery_hint"),
    fields: [input.node, title.node, tags.node, status.node, pages.node, limit.node],
    submit: L("js.start"),
    onSubmit: async () => {
      const body = { input: input.input.value.trim(), status: status.input.value };
      if (!body.input) throw new Error(L("js.query_required"));
      if (title.input.value.trim()) body.title = title.input.value.trim();
      const names = splitTags(tags.input.value);
      if (names.length) body.tags = names;
      body.max_pages = whole(pages.input, L("js.pages"), 1, 1000);
      body.limit = whole(limit.input, L("js.limit"), 1, 100000);
      remember({ max_pages: body.max_pages, limit: body.limit });
      const result = await api("POST", "/galleries", body);
      started(result, true);
    },
  });
}

export function collectMore(slug) {
  const input = field(L("js.query_again"), { type: "text", maxlength: 2000, autocomplete: "off", spellcheck: false });
  const { pages, limit } = numberFields();
  sheet({
    title: L("js.collect_more"),
    intro: L("js.collect_more_hint"),
    fields: [input.node, pages.node, limit.node],
    submit: L("js.start"),
    onSubmit: async (close) => {
      const body = {};
      if (input.input.value.trim()) body.input = input.input.value.trim();
      body.max_pages = whole(pages.input, L("js.pages"), 1, 1000);
      body.limit = whole(limit.input, L("js.limit"), 1, 100000);
      remember({ max_pages: body.max_pages, limit: body.limit });
      await api("POST", "/galleries/" + enc(slug) + "/collect", body);
      close();
      started({}, false);
    },
  });
}

export function findSimilar(slug, key) {
  const { pages, limit } = numberFields();
  sheet({
    title: L("js.find_similar"),
    intro: L("js.find_similar_hint"),
    fields: [pages.node, limit.node],
    submit: L("js.start"),
    onSubmit: async (close) => {
      const body = {};
      body.max_pages = whole(pages.input, L("js.pages"), 1, 1000);
      body.limit = whole(limit.input, L("js.limit"), 1, 100000);
      await api("POST", "/galleries/" + enc(slug) + "/items/" + enc(key) + "/similar", body);
      close();
      started({}, false);
    },
  });
}

// Ask for a target gallery; resolves through `choose(slug)`.
export function moveTo(count, choose) {
  const target = field(L("js.target_gallery"), { type: "text", maxlength: 120, autocomplete: "off", spellcheck: false, required: true });
  sheet({
    title: L("js.move_title", { count }),
    intro: L("js.move_hint"),
    fields: [target.node],
    submit: L("js.move"),
    onSubmit: async (close) => {
      const slug = target.input.value.trim().replace(/^.*\/g\//, "").replace(/\/.*$/, "");
      if (!slug) throw new Error(L("js.target_required"));
      await choose(slug);
      close();
    },
  });
}

// ----- search by image ----------------------------------------------------------------

const PASTE_KEY = /Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent) ? "⌘V" : "Ctrl+V";

// The first picture on the clipboard, named after the moment when it has no useful name.
function pastedPicture(clipboard) {
  const file = [...(clipboard?.files || [])].find((f) => f.type.startsWith("image/"))
    || [...(clipboard?.items || [])].find((i) => i.kind === "file" && i.type.startsWith("image/"))?.getAsFile();
  if (!file) return null;
  if (file.name && file.name !== "image.png" && file.name !== "image") return file;
  const now = new Date();
  const pad = (n) => String(n).padStart(2, "0");
  const stamp = `${now.getFullYear()}-${pad(now.getMonth() + 1)}-${pad(now.getDate())} ${pad(now.getHours())}.${pad(now.getMinutes())}.${pad(now.getSeconds())}`;
  const ext = (file.type.split("/")[1] || "png").replace("jpeg", "jpg");
  return new File([file], `Pasted ${stamp}.${ext}`, { type: file.type, lastModified: Date.now() });
}

const isTextField = (target) => target instanceof HTMLElement
  && (target.isContentEditable || target.matches("textarea, input:not([type=file]):not([type=button]):not([type=submit])"));

let open = null;

// Search by image. `slug` adds the results to that gallery; without it a new one is made.
export function searchByImage(slug, first) {
  if (open) {
    if (first) open.choose(first);
    return;
  }
  const hint = el("span", { className: "drop-hint", text: L("js.drop_hint", { key: PASTE_KEY }) });
  const details = el("span", { className: "drop-details", hidden: true });
  const picture = el("img", { alt: "", hidden: true, className: "drop-picture" });
  const input = el("input", { type: "file", accept: TYPES.join(","), hidden: true });
  const drop = el("label", { className: "staff-drop", tabIndex: 0 }, input, picture, hint, details);
  const address = field(L("js.picture_url"), { type: "url", placeholder: "https://…", autocomplete: "off", spellcheck: false, inputmode: "url" });
  const name = slug ? null : field(L("js.title_optional"), { type: "text", maxlength: 200, autocomplete: "off" });
  const { pages, limit } = numberFields();
  let file = null;
  let preview = null;
  const maxBytes = ((data.limits && data.limits.image_mib) || 0) * 1024 * 1024;
  const dialog = sheet({
    title: L("js.search_image"),
    intro: slug ? L("js.search_image_into") : L("js.search_image_new"),
    fields: [drop, address.node, name && name.node, pages.node, limit.node],
    submit: L("js.upload_search"),
    onSubmit: async (close) => {
      const common = {
        max_pages: whole(pages.input, L("js.pages"), 1, 1000),
        limit: whole(limit.input, L("js.limit"), 1, 100000),
      };
      remember(common);
      let result;
      if (file) {
        const form = new FormData();
        form.append("file", file, file.name);
        if (slug) form.append("gallery", slug);
        if (name && name.input.value.trim()) form.append("title", name.input.value.trim());
        if (common.max_pages) form.append("max_pages", String(common.max_pages));
        if (common.limit) form.append("limit", String(common.limit));
        result = await api("POST", "/uploads", form);
      } else if (address.input.value.trim()) {
        const body = { url: address.input.value.trim() };
        if (slug) body.gallery = slug;
        if (name && name.input.value.trim()) body.title = name.input.value.trim();
        Object.assign(body, Object.fromEntries(Object.entries(common).filter(([, v]) => v !== undefined)));
        result = await api("POST", "/uploads", body);
      } else throw new Error(L("js.picture_required"));
      close();
      started(result, !slug);
    },
  });
  const clear = () => {
    file = null;
    input.value = "";
    picture.hidden = true;
    picture.removeAttribute("src");
    hint.textContent = L("js.drop_hint", { key: PASTE_KEY });
    details.hidden = true;
    drop.classList.remove("has-file");
    if (preview) URL.revokeObjectURL(preview);
    preview = null;
  };
  const choose = (picked) => {
    dialog.error.hidden = true;
    if (!picked) return;
    const supported = picked.type ? TYPES.includes(picked.type) : /\.(jpe?g|png|gif|webp|bmp)$/i.test(picked.name);
    if (!supported) {
      dialog.error.textContent = L("js.picture_type");
      dialog.error.hidden = false;
      return;
    }
    if (maxBytes && picked.size > maxBytes) {
      dialog.error.textContent = L("js.picture_large", { size: formatBytes(maxBytes) });
      dialog.error.hidden = false;
      return;
    }
    address.input.value = "";
    clear();
    file = picked;
    preview = URL.createObjectURL(picked);
    picture.src = preview;
    picture.hidden = false;
    hint.textContent = picked.name;
    details.textContent = formatBytes(picked.size);
    details.hidden = false;
    drop.classList.add("has-file");
  };
  open = { choose };
  input.addEventListener("change", () => choose(input.files[0]));
  drop.addEventListener("keydown", (event) => {
    if (event.target !== drop || (event.key !== "Enter" && event.key !== " ")) return;
    event.preventDefault();
    input.click();
  });
  drop.addEventListener("dragover", (event) => {
    event.preventDefault();
    drop.classList.add("dragging");
  });
  drop.addEventListener("dragleave", () => drop.classList.remove("dragging"));
  drop.addEventListener("drop", (event) => {
    event.preventDefault();
    event.stopPropagation();
    drop.classList.remove("dragging");
    choose(event.dataTransfer.files[0]);
  });
  address.input.addEventListener("input", () => {
    if (address.input.value.trim()) clear();
  });
  const paste = (event) => {
    const picked = pastedPicture(event.clipboardData);
    if (picked) {
      event.preventDefault();
      choose(picked);
      return;
    }
    if (isTextField(event.target)) return;
    const text = (event.clipboardData?.getData("text/plain") || "").trim();
    event.preventDefault();
    if (/^https?:\/\/\S+$/i.test(text)) {
      clear();
      address.input.value = text;
    } else {
      dialog.error.textContent = L("js.clipboard_empty");
      dialog.error.hidden = false;
    }
  };
  document.addEventListener("paste", paste);
  dialog.dialog.addEventListener("close", () => {
    document.removeEventListener("paste", paste);
    if (preview) URL.revokeObjectURL(preview);
    open = null;
  });
  if (first) choose(first);
  else drop.focus();
}

// Drop or paste a picture anywhere on the page to search by it.
export function enableGlobalPicture(slug) {
  if (!can.upload || (!slug && !can.create)) return;
  const hasFiles = (event) => [...(event.dataTransfer?.types || [])].includes("Files");
  document.addEventListener("dragover", (event) => {
    if (hasFiles(event)) event.preventDefault();
  });
  document.addEventListener("drop", (event) => {
    if (!hasFiles(event) || open) return;
    event.preventDefault();
    searchByImage(slug, event.dataTransfer.files[0]);
  });
  document.addEventListener("paste", (event) => {
    if (open || document.querySelector("dialog[open]")) return;
    const picked = pastedPicture(event.clipboardData);
    if (!picked || isTextField(event.target)) return;
    event.preventDefault();
    searchByImage(slug, picked);
  });
}
