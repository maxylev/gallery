// Shared helpers of the staff scripts: page data, messages, the write API and small DOM tools.
// Loaded only for signed-in staff; the data comes from <script type="application/json" id="staff-data">.

const blob = document.getElementById("staff-data");
export const data = blob ? JSON.parse(blob.textContent) : { labels: {}, can: {}, page: null };
export const can = data.can || {};

// A message of the staff catalog, with {name} placeholders filled in.
// The blob holds the `staff.js.*` catalog keys without their prefix (`js.edit` -> `edit`).
export function L(key, values) {
  const name = key.startsWith("js.") ? key.slice(3) : key;
  let text = (data.labels && data.labels[name]) || key;
  if (values) for (const [name, value] of Object.entries(values)) text = text.split("{" + name + "}").join(String(value));
  return text;
}

export function el(tag, props, ...children) {
  const node = document.createElement(tag);
  for (const [name, value] of Object.entries(props || {})) {
    if (value === undefined || value === null || value === false) continue;
    if (name === "className") node.className = value;
    else if (name === "text") node.textContent = value;
    else if (name in node && name !== "list") node[name] = value;
    else node.setAttribute(name, value === true ? "" : value);
  }
  for (const child of children.flat()) {
    if (child === null || child === undefined || child === false) continue;
    node.append(child.nodeType ? child : document.createTextNode(String(child)));
  }
  return node;
}

export class ApiError extends Error {
  constructor(status, code, message) {
    super(message);
    this.status = status;
    this.code = code;
  }
}

// One request to the write API. JSON bodies are encoded here; FormData is sent as it is.
export async function api(method, path, body) {
  const headers = { Accept: "application/json", "X-CSRF-Token": data.csrf || "" };
  const options = { method, headers, credentials: "same-origin" };
  if (body instanceof FormData) options.body = body;
  else if (body !== undefined) {
    headers["Content-Type"] = "application/json";
    options.body = JSON.stringify(body);
  }
  let response;
  try {
    response = await fetch(data.api + path, options);
  } catch (error) {
    throw new ApiError(0, "network", L("js.network_error"));
  }
  let payload = null;
  try {
    payload = await response.json();
  } catch (error) {
    payload = null;
  }
  if (!response.ok) {
    const message = payload && typeof payload.error === "string" ? payload.error : L("js.failed");
    throw new ApiError(response.status, (payload && payload.code) || "error", message);
  }
  return payload;
}

export const enc = encodeURIComponent;

// A short message that fades away; errors stay until closed.
let toasts = null;
export function toast(message, kind) {
  if (!toasts) {
    toasts = el("div", { className: "staff-toasts", role: "status" });
    document.body.append(toasts);
  }
  const node = el("p", { className: "staff-toast" + (kind === "error" ? " staff-toast-error" : "") }, message);
  toasts.append(node);
  const close = () => node.remove();
  node.addEventListener("click", close);
  if (kind !== "error") setTimeout(close, 4000);
}

export function fail(error) {
  toast(error && error.message ? error.message : L("js.failed"), "error");
}

export function formatBytes(bytes) {
  if (bytes < 1024) return bytes + " B";
  if (bytes < 1024 * 1024) return (bytes / 1024).toFixed(0) + " KiB";
  return (bytes / 1024 / 1024).toFixed(1) + " MiB";
}

// A modal dialog with a form. `fields` are nodes; `onSubmit` may throw to show an error.
export function sheet({ title, intro, fields, submit, onSubmit, cancel }) {
  const error = el("p", { className: "form-error", role: "alert", hidden: true });
  const cancelButton = el("button", { type: "button", className: "staff-button", text: cancel || L("js.cancel") });
  const submitButton = el("button", { type: "submit", className: "staff-button staff-primary", text: submit || L("js.ok") });
  const heading = el("h2", { text: title });
  const form = el("form", { noValidate: true, className: "staff-form" }, heading, intro ? el("p", { className: "muted", text: intro }) : null, fields, error, el("div", { className: "staff-actions-row" }, cancelButton, submitButton));
  const dialog = el("dialog", { className: "staff-dialog" }, form);
  document.body.append(dialog);
  const close = () => {
    dialog.close();
    dialog.remove();
  };
  cancelButton.addEventListener("click", close);
  dialog.addEventListener("click", (event) => {
    if (event.target === dialog) close();
  });
  dialog.addEventListener("cancel", () => setTimeout(() => dialog.remove(), 0));
  form.addEventListener("input", () => (error.hidden = true));
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    submitButton.disabled = true;
    try {
      await onSubmit(close);
    } catch (problem) {
      error.textContent = problem && problem.message ? problem.message : L("js.failed");
      error.hidden = false;
      submitButton.disabled = false;
    }
  });
  dialog.showModal();
  return { dialog, close, form, submit: submitButton, error };
}

export function field(label, props, control) {
  const input = control || el("input", props);
  return { node: el("label", { className: "staff-field" }, el("span", { text: label }), input), input };
}

export function confirmAction(message, label) {
  return new Promise((resolve) => {
    let answered = false;
    const dialog = sheet({
      title: message,
      submit: label || L("js.ok"),
      fields: [],
      onSubmit: async (close) => {
        answered = true;
        close();
        resolve(true);
      },
    });
    dialog.dialog.addEventListener("close", () => {
      if (!answered) resolve(false);
    });
  });
}

// Parse "a, b, c" into a list of non-empty names.
export function splitTags(text) {
  return text.split(",").map((t) => t.trim()).filter(Boolean);
}

export function href(path) {
  return (data.prefix || "") + path;
}
