// Search suggestions: an ARIA combobox with a listbox of galleries and tags.
const DELAY = 200;
let counter = 0;

export function init() {
  document.querySelectorAll("input[data-suggest]").forEach(enhance);
}

function enhance(input) {
  const form = input.form;
  if (!form) return;
  const prefix = document.body.dataset.prefix || "";
  const labels = { galleries: document.body.dataset.lGalleries || "", tags: document.body.dataset.lTags || "" };
  const id = "suggest-" + ++counter;

  const wrap = document.createElement("div");
  wrap.className = "suggest-wrap";
  input.parentNode.insertBefore(wrap, input);
  wrap.appendChild(input);
  const list = document.createElement("ul");
  list.id = id;
  list.className = "suggest";
  list.setAttribute("role", "listbox");
  list.hidden = true;
  wrap.appendChild(list);

  input.setAttribute("role", "combobox");
  input.setAttribute("aria-autocomplete", "list");
  input.setAttribute("aria-expanded", "false");
  input.setAttribute("aria-controls", id);

  let timer = 0;
  let controller = null;
  let options = [];
  let active = -1;

  function close() {
    list.hidden = true;
    list.textContent = "";
    options = [];
    active = -1;
    input.setAttribute("aria-expanded", "false");
    input.removeAttribute("aria-activedescendant");
  }

  function select(index) {
    options.forEach((option, i) => option.setAttribute("aria-selected", i === index ? "true" : "false"));
    active = index;
    if (index >= 0) {
      input.setAttribute("aria-activedescendant", options[index].id);
      options[index].scrollIntoView({ block: "nearest" });
    } else {
      input.removeAttribute("aria-activedescendant");
    }
  }

  function render(data) {
    list.textContent = "";
    options = [];
    const groups = [
      [data.galleries || [], "galleries", (g) => g.title],
      [data.tags || [], "tags", (t) => t.name],
    ];
    for (const [items, key, label] of groups) {
      if (!items.length) continue;
      const heading = document.createElement("li");
      heading.className = "group";
      heading.setAttribute("role", "presentation");
      heading.textContent = labels[key];
      list.appendChild(heading);
      for (const item of items) {
        const option = document.createElement("li");
        option.id = id + "-" + options.length;
        option.setAttribute("role", "option");
        option.setAttribute("aria-selected", "false");
        option.dataset.href = prefix + item.path;
        option.textContent = label(item);
        option.addEventListener("mousedown", (event) => {
          event.preventDefault();
          location.href = option.dataset.href;
        });
        list.appendChild(option);
        options.push(option);
      }
    }
    const open = options.length > 0;
    list.hidden = !open;
    input.setAttribute("aria-expanded", String(open));
    active = -1;
    input.removeAttribute("aria-activedescendant");
  }

  async function fetchSuggestions() {
    const q = input.value.trim();
    if (q.length < 2) return close();
    if (controller) controller.abort();
    controller = new AbortController();
    try {
      const response = await fetch("/api/v1/suggest?q=" + encodeURIComponent(q), {
        signal: controller.signal,
        headers: { Accept: "application/json" },
      });
      if (!response.ok) return close();
      render(await response.json());
    } catch (error) {
      if (error.name !== "AbortError") close();
    }
  }

  input.addEventListener("input", () => {
    clearTimeout(timer);
    timer = setTimeout(fetchSuggestions, DELAY);
  });
  input.addEventListener("keydown", (event) => {
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      if (!options.length) return;
      event.preventDefault();
      if (event.key === "ArrowDown") select(active + 1 >= options.length ? 0 : active + 1);
      else select(active <= 0 ? options.length - 1 : active - 1);
    } else if (event.key === "Enter" && active >= 0) {
      event.preventDefault();
      location.href = options[active].dataset.href;
    } else if (event.key === "Escape" && !list.hidden) {
      event.preventDefault();
      close();
    }
  });
  input.addEventListener("blur", () => setTimeout(close, 120));
  form.addEventListener("submit", close);
}
