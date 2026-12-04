// Progressive enhancement entry point: view beacon, search suggestions, image viewer.
const view = document.body.dataset.view;
if (view && /^[gi]:\d+$/.test(view) && navigator.sendBeacon) {
  // Once per page view; the server ignores bots and repeated views.
  navigator.sendBeacon("/v", view);
}

if (document.querySelector("[data-suggest]")) {
  import("./suggest.js").then((m) => m.init()).catch(() => {});
}
if (document.querySelector("[data-viewer]")) {
  import("./viewer.js").then((m) => m.init()).catch(() => {});
}
