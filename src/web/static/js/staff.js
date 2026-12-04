// Entry point of the staff tools. Loaded as a module only for signed-in staff.
import { can, data } from "./staff-core.js";
import { newGallery, searchByImage, enableGlobalPicture } from "./staff-dialogs.js";
import { initDashboard, initIndicator } from "./staff-jobs.js";

const page = data.page || {};

document.querySelector("[data-staff-new]")?.addEventListener("click", () => newGallery());
document.querySelector("[data-staff-upload]")?.addEventListener("click", () => searchByImage(page.kind === "gallery" && page.caps && page.caps.upload ? page.gallery.slug : null));

if (can.jobs) initIndicator();

if (page.kind === "dashboard") {
  if (can.jobs) initDashboard();
} else {
  enableGlobalPicture(page.kind === "gallery" && page.caps && page.caps.upload ? page.gallery.slug : null);
}
if (page.kind === "gallery" || page.kind === "image") {
  import("./staff-gallery.js").then((m) => (page.kind === "gallery" ? m.initGallery(page) : m.initImage(page))).catch(() => {});
}
