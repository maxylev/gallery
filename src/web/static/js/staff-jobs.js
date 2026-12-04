// Jobs: the toolbar indicator (polls only while something is active) and the dashboard list.
import { api, data, el, fail, L, can } from "./staff-core.js";

const FAST = 3000;
let timer = null;
let indicator = null;
let listeners = [];

export function onJobs(callback) {
  listeners.push(callback);
}

function describe(job) {
  const p = job.progress || {};
  const parts = [];
  if (p.max_pages) parts.push(L("js.job_page", { page: p.page || 0, max: p.max_pages }));
  if (p.saved) parts.push(L("js.job_saved", { n: p.saved }));
  if (p.review) parts.push(L("js.job_review", { n: p.review }));
  if (p.duplicates) parts.push(L("js.job_duplicates", { n: p.duplicates }));
  if (p.linked) parts.push(L("js.job_linked", { n: p.linked }));
  if (p.total) parts.push(L("js.job_enriched", { done: p.handled || 0, total: p.total }));
  if (job.error) parts.push(job.error);
  return parts.join(" · ");
}

function safeUrl(text) {
  try {
    const url = new URL(text);
    return url.protocol === "https:" || url.protocol === "http:" ? url.href : null;
  } catch (error) {
    return null;
  }
}

async function command(job, name, after) {
  try {
    await api("POST", "/jobs/" + job.id + "/" + name);
    after();
  } catch (error) {
    fail(error);
    after();
  }
}

// One row of the dashboard list.
function row(job, refresh) {
  const challenge = job.challenge && safeUrl(job.challenge);
  const actions = el("span", { className: "staff-job-actions" });
  const button = (label, name) => el("button", { type: "button", className: "staff-button", text: label, onclick: () => command(job, name, refresh) });
  if (job.state === "verifying") {
    if (challenge) actions.append(el("a", { className: "staff-button", href: challenge, target: "_blank", rel: "noopener noreferrer", text: L("js.open_captcha") }));
    actions.append(button(L("js.continue"), "continue"));
  }
  if (job.state === "running" || job.state === "verifying") actions.append(button(L("js.stop"), "stop"));
  if (job.state === "queued") actions.append(button(L("js.cancel"), "cancel"));
  if (job.can_retry) actions.append(button(L("js.retry"), "retry"));
  const gallery = job.gallery ? el("a", { href: (data.prefix || "") + job.gallery.path, text: job.gallery.title }) : null;
  return el("li", { className: "staff-job staff-job-" + job.state },
    el("span", { className: "staff-job-head" }, "#" + job.id + " ", el("strong", { text: L("js.kind_" + job.kind) }), " ", el("span", { className: "staff-state", text: L("js.state_" + job.state) })),
    gallery ? el("span", { className: "staff-job-gallery" }, gallery) : null,
    el("span", { className: "staff-job-progress muted", text: describe(job) }),
    job.state === "verifying" ? el("span", { className: "staff-job-note", text: L("js.captcha_hint") }) : null,
    actions);
}

async function poll() {
  timer = null;
  let list;
  try {
    list = await api("GET", "/jobs?active=1");
  } catch (error) {
    return schedule(FAST * 3);
  }
  const jobs = list.items || [];
  if (indicator) {
    indicator.hidden = jobs.length === 0;
    indicator.textContent = list.waiting_for_captcha ? L("js.captcha_waiting", { count: list.waiting_for_captcha }) : L("js.jobs_running", { count: jobs.length });
    indicator.classList.toggle("staff-alert", list.waiting_for_captcha > 0);
  }
  for (const callback of listeners) callback(jobs);
  // Keep polling only while something is active.
  if (jobs.length) schedule(FAST);
}

function schedule(delay) {
  if (timer === null) timer = setTimeout(poll, delay);
}

// Look for jobs now (after the user started one).
export function kick() {
  if (!can.jobs) return;
  if (timer !== null) clearTimeout(timer);
  timer = null;
  schedule(300);
}

export function initIndicator() {
  indicator = document.querySelector("[data-staff-jobs]");
  if (!indicator) return;
  schedule(0);
  document.addEventListener("staff:job", kick);
}

// The dashboard's job list: active jobs live, plus the latest finished ones.
export function initDashboard() {
  const list = document.querySelector("[data-staff-joblist]");
  if (!list) return;
  const empty = document.querySelector("[data-staff-jobs-empty]");
  let busy = false;
  const refresh = async () => {
    if (busy) return;
    busy = true;
    try {
      const all = await api("GET", "/jobs");
      const jobs = all.items || [];
      list.replaceChildren(...jobs.map((job) => row(job, refresh)));
      if (empty) empty.hidden = jobs.length > 0;
      const active = jobs.some((j) => ["queued", "running", "verifying"].includes(j.state));
      if (active) setTimeout(refresh, FAST);
    } catch (error) {
      fail(error);
    } finally {
      busy = false;
    }
  };
  refresh();
  document.addEventListener("staff:job", refresh);
}

