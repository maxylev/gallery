# Theming

The default design is a clean, responsive layout with light and dark themes.
You can restyle it in layers, from a few settings up to replacing templates:

1. **`[site]` settings**: name, texts, colors, logo, favicon, custom CSS.
2. **A `theme_dir`**: replace or add templates, static files, and translations.

## `[site]` keys

```toml
[site]
name = "Example Images"
title = "Example Images: free image galleries"   # the home page title (default: name)
tagline = "Search thousands of galleries"
description = "Browse and search galleries of images collected from the web."
base_url = "https://images.example.com"
theme_dir = "/etc/yandex/theme"
custom_css = "custom.css"        # a file in theme_dir, loaded after the default styles
logo = "logo.svg"
favicon = "favicon.ico"
og_image = "share.png"           # shown when pages are shared
twitter = "@example"
accent_color = "#0b6bcb"
items_per_page = 48
head_html = '<meta name="google-site-verification" content="…">'
footer_html = '<a href="mailto:hello@example.com">Contact</a>'

[site.colors]
bg = "#fbfbfd"
dark-bg = "#0d1117"
```

| Key | Effect |
| --- | --- |
| `name`, `title`, `tagline`, `description` | The brand, home page title, and texts (also used in metadata and the web app manifest) |
| `logo`, `favicon`, `og_image`, `custom_css` | A URL (`https://…` or `/path`) or a file name in `theme_dir` (or `theme_dir/static`), which is published as a static file. A file name without `theme_dir` is an error |
| `accent_color` | `#rgb` or `#rrggbb`. Sets `--accent`, and `--accent-fg` is picked (dark or white) for readable text on it |
| `colors` | Overrides CSS variables; see below |
| `items_per_page` | Cards and tiles per page, 1–200 |
| `head_html`, `footer_html` | Trusted HTML inserted unescaped; see the caveats below |
| `[site.csp]`, `robots_extra` | Extra Content-Security-Policy sources per directive, and `robots.txt` lines |

### CSS variables

Everything in the stylesheet is a custom property. `[site.colors]` entries
become variables in the generated `css/theme.css`: `bg = "#fbfbfd"` sets
`--bg`. Names are lowercase letters, digits, and `-`; values may only use
letters, digits, and ` #%.,()-/` (so `rgb(10 20 30 / .5)` is fine). An entry
named with the prefix `dark-` applies to the dark theme only
(`dark-bg` sets `--bg` there). The defaults:

| Variable | Meaning |
| --- | --- |
| `--bg`, `--surface` | Page and card backgrounds |
| `--fg`, `--muted` | Text and secondary text |
| `--border` | Lines |
| `--link` | Link color |
| `--accent`, `--accent-fg` | Highlight and the text on it (set by `accent_color`) |
| `--shadow`, `--radius`, `--gap` | Shadow, corner radius, spacing |
| `--row` | Target height of a justified picture row |
| `--max` | Maximum content width |
| `--font` | Font stack |

Dark mode follows the visitor’s system setting and the theme switch (stored in
the browser). Put anything else in `custom_css`, which loads after the defaults.

## A theme folder

`site.theme_dir` is read **once at startup** (restart to apply changes):

```text
theme/
├── templates/
│   ├── home.html              # replaces the embedded home.html
│   └── partials/footer.html   # subfolders use /
├── static/
│   ├── css/site.css           # replaces a static file, or adds one
│   └── logo.svg
└── locales/
    ├── en.toml                # merged over the English catalog
    └── es.toml
```

- `templates/<name>.html` replaces an embedded [template](https://github.com/maxylev/gallery/tree/main/src/web/templates)
  of the same name or adds a new one. Start from the embedded file: the
  templates are `base`, `home`, `search`, `galleries`, `listing`, `images`,
  `tags`, `tag`, `gallery`, `image`, `error`, and the partials `header`,
  `footer`, `lang`, `card`, `tile`, `pager`, `chip`, `crumbs`, `seo`, and
  `staff_bar`. They use [minijinja](https://docs.rs/minijinja) (Jinja syntax) with
  auto-escaping.
- `static/<path>` replaces or adds a static file. All static files are served
  under a fingerprinted prefix, `/static/<fingerprint>/<path>`, and cached as
  immutable. The fingerprint is a hash of all paths and contents, so a changed
  file gets a new URL. In templates, `asset("css/site.css")` returns the
  current URL of a static file (and fails if there is no such file).
- `locales/<lang>.toml` is merged over the embedded catalog of that language.
  See [Languages](./i18n#override-strings).

Templates receive these variables on every page: `lang`, `dir` (`ltr`/`rtl`),
`p` (the language URL prefix), `home`, `nav` (links), `site` (`name`,
`tagline`, `twitter`, `multilingual`), `head`, `css`, `theme_js`, `app_js`,
`icon`, `logo`, `head_html`, `footer_html`, `year`, `crumbs`, `langs`, and a
`staff` variable (null for visitors), plus the data of the page itself. The
function `t("key", name=value…)` translates a message.

::: tip Staff markup
`base.html` shows the staff bar, stylesheet, and scripts only when `staff` is
set, and `gallery.html` and `image.html` provide `gallery_tools` and
`image_tools` blocks for the editing tools. Keep those blocks when you override
a template, or staff lose their tools. Public pages are cached **without**
staff markup; never render staff-only content outside `{% if staff %}`.
:::

## Head and footer HTML

`head_html` and `footer_html` are inserted as is, from trusted operator
configuration. Remember:

- They appear on every page, including cached public ones. Do not put anything
  private or per-user in them.
- The strict **Content-Security-Policy** blocks inline scripts, inline styles,
  and remote scripts or styles:

  ```text
  default-src 'self'; img-src 'self' data:; script-src 'self'; style-src 'self';
  frame-ancestors 'none'; base-uri 'none'; form-action 'self'; object-src 'none'
  ```

  So an inline `<script>` never runs, and `<script src="https://stats.example/s.js">`
  needs a policy change. The `[site.csp]` table **adds sources** to the policy,
  one list per directive:

  ```toml
  [site]
  head_html = '<script defer src="https://stats.example/s.js"></script>'

  [site.csp]
  script-src = ["https://stats.example"]
  connect-src = ["https://stats.example"]
  img-src = ["https://img.example"]
  ```

  The table is merged into the policy, not appended to it: the sources of a
  directive the default already has (`script-src`, `style-src`, `img-src`,
  `default-src`, `object-src`, ...) join that directive's own list, each source
  once, so the header stays valid and browsers honor it. A directive the
  default does not have (`connect-src`, `font-src`, `frame-src`, `media-src`,
  `script-src-elem`, ...) is added; an empty list adds a directive without
  sources, such as `upgrade-insecure-requests = []`. The result is
  deterministic: the default's directives keep their order, new ones follow in
  alphabetical order. For the example above the header contains
  `script-src 'self' https://stats.example` and
  `img-src 'self' data: https://img.example` exactly once each.

  The table is checked when the file is loaded: a directive name is lowercase
  letters and `-`, a source is a single token (no spaces, `;`, `,` or control
  characters, so one source can never open another directive), and `'none'`
  cannot be added because the table only widens the policy. Beyond that the
  operator is trusted: a source such as `'unsafe-inline'`, `'unsafe-eval'` or
  `*` is accepted and weakens the policy exactly as it says. Prefer an exact
  origin.
- Meta tags (such as search engine verification) are not affected by CSP.
- A `custom_css`, `logo`, or `favicon` that is a remote URL is loaded by the
  browser and must be allowed by CSP; prefer a file in `theme_dir`.

Media and thumbnails are served with `default-src 'none'; sandbox`, whatever
you configure.

## Staff interface

The staff bar, dialogs, and dashboard use `css/staff.css` and the
`staff*.js` modules. They can be overridden like any static file, and their
texts come from the `staff.*` message keys, so they are translated in the same
`locales` files.
