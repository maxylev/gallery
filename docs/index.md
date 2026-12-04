---
layout: home
title: Archive Yandex Images, or run them as a website

hero:
  name: gallery
  text: Your image searches, archived or published
  tagline: Save original files from Yandex Images to a folder with an offline gallery, or run the same collections as a fast, search-engine-indexable website. No account, no browser automation.
  image:
    src: /logo.svg
    alt: gallery logo
  actions:
    - theme: brand
      text: Get started
      link: /guide/getting-started
    - theme: alt
      text: Run a website
      link: /guide/site
    - theme: alt
      text: GitHub
      link: https://github.com/maxylev/gallery

features:
  - icon: <svg viewBox="0 0 24 24"><path d="M12 4v11m-4.5-4.5L12 15l4.5-4.5M5 19h14"/></svg>
    title: Originals, not previews
    details: Downloads the full-size original of every result and verifies it decodes. A thumbnail is never saved in its place.
  - icon: <svg viewBox="0 0 24 24"><rect x="3.5" y="4.5" width="17" height="15" rx="2"/><path d="m3.5 16 5-5 4 4 3-3 5 5"/><circle cx="15.5" cy="9" r="1.5"/></svg>
    title: Offline gallery
    details: One self-contained index.html with a justified grid, filters, sorting, a full-screen viewer, and light and dark themes.
  - icon: <svg viewBox="0 0 24 24"><rect x="4" y="8" width="12" height="12" rx="2"/><path d="M8 4h10a2 2 0 0 1 2 2v10"/></svg>
    title: Similar images, as deep as you like
    details: Find images similar to any archived one, or to a picture you upload, then press ↓ to explore them, and ↓ again for theirs.
  - icon: <svg viewBox="0 0 24 24"><path d="M4 12a8 8 0 0 1 14-5.3M20 12a8 8 0 0 1-14 5.3"/><path d="M18 3v4h-4M6 21v-4h4"/></svg>
    title: Resumable and safe to stop
    details: Every image is checkpointed. Press Ctrl+C at any time and the index and gallery are saved; rerun to continue.
  - icon: <svg viewBox="0 0 24 24"><rect x="3.5" y="5" width="17" height="12" rx="2"/><path d="M8 21h8M12 17v4"/><path d="m8 10 2 2-2 2M12.5 14H16"/></svg>
    title: A website, when you want one
    details: gallery --serve publishes galleries with server-rendered pages for every gallery and image, sitemaps, seven languages, rankings, and a hidden staff login.
  - icon: <svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="8"/><path d="M4 12h16M12 4c2.5 2.5 2.5 13.5 0 16M12 4c-2.5 2.5-2.5 13.5 0 16"/></svg>
    title: Built for search engines
    details: Canonical URLs, hreflang, Open Graph, JSON-LD, and sharded sitemaps that scale to billions of URLs.
  - icon: <svg viewBox="0 0 24 24"><path d="M12 3 5 6v5c0 4.5 3 8.5 7 10 4-1.5 7-5.5 7-10V6z"/><path d="m9 12 2 2 4-4"/></svg>
    title: Private and bounded
    details: Reads no browser cookies, blocks private network addresses, and limits sizes, rates, and concurrency. AI text and evaluation are strictly opt-in.
---

<div class="yx-home">

<section class="yx-section">

## Three steps to your first archive

<p class="yx-lead">Install the command-line tool with Cargo, search, and open the gallery. That's it.</p>

<div class="yx-steps">
<div class="yx-step">
<span class="yx-num">1</span>
<h3>Install</h3>
<p>Requires Rust 1.89 or newer.</p>

```sh
cargo install gallery
```

</div>
<div class="yx-step">
<span class="yx-num">2</span>
<h3>Archive a search</h3>
<p>Any text query or Yandex Images URL.</p>

```sh
gallery "macro nature" \
  -o nature --offline
```

</div>
<div class="yx-step">
<span class="yx-num">3</span>
<h3>Browse</h3>
<p>Open the gallery from disk, or run the website.</p>

```sh
open nature/index.html
gallery --serve
```

</div>
</div>

</section>

<section class="yx-section">

## A gallery that works without the internet

<p class="yx-lead">Filter, sort, and browse thousands of images. Keyboard-first, touch-friendly, and it remembers where you were when you refresh.</p>

<div class="yx-shots">
<figure class="yx-shot">
<img src="/gallery.png" alt="The offline gallery: a justified grid of archived photos with status filters, search, and sorting" loading="lazy">
<figcaption><strong>Grid.</strong> Justified rows, status and shape filters, text search, and sorting — loaded in batches for large archives.</figcaption>
</figure>
<figure class="yx-shot">
<img src="/similar.png" alt="The full-screen viewer showing a photo with its similar images" loading="lazy">
<figcaption><strong>Viewer.</strong> ← → to browse, ↓ for similar images, ↑ to go back. The original is always one click away.</figcaption>
</figure>
</div>

</section>

<section class="yx-section">

## Clear progress, readable results

<p class="yx-lead">A live status line while it works, and a summary you can read at a glance. Pipe it, and you get JSON instead.</p>

<div class="yx-terminal">
<div class="yx-terminal-bar"><span></span><span></span><span></span></div>

<pre><span class="c-dim">$</span> gallery "Macro photography nature" --output nature --offline --progress
<span class="c-dim">gallery:</span> <span class="c-ok">✓</span> page 1: 30 results, 26 new
<span class="c-dim">gallery:</span> <span class="c-ok">✓</span> page 2: 30 results, 30 new
<span class="c-ok">✓</span> <span class="c-b">Read 2 results pages — the --max-pages limit. Raise it to continue.</span>

  Saved                  56
  In review               0
  Duplicates              4  <span class="c-dim">already archived or identical</span>
  Unavailable             0

<span class="c-b">Gallery</span>  <span class="c-acc">file:///Users/you/nature/index.html</span></pre>

</div>

</section>

<section class="yx-cta">

## Ready to build your archive?

<p>Read the guide, put a site online, or jump straight to the command-line reference.</p>

<a class="primary" href="./guide/getting-started">Get started</a>
<a class="secondary" href="./guide/deploy">Deploy on a server</a>
<a class="secondary" href="./reference/cli">CLI reference</a>

</section>

</div>
