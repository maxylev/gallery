import { defineConfig } from 'vitepress'

// GitHub Pages serves the site from /<repository>/. The workflow sets
// DOCS_BASE from the repository name; use "/" for a custom domain.
const base = process.env.DOCS_BASE ?? '/gallery/'
const repository = 'https://github.com/maxylev/gallery'

export default defineConfig({
  base,
  lang: 'en-US',
  title: 'gallery',
  titleTemplate: ':title · gallery',
  description:
    'Archive Yandex Images results to a folder with an offline gallery, or run them as a fast, search-engine-indexable image website.',
  cleanUrls: true,
  // The guides link to the local server at http://localhost:8787/.
  ignoreDeadLinks: 'localhostLinks',
  head: [
    ['link', { rel: 'icon', type: 'image/svg+xml', href: `${base}logo.svg` }],
    ['meta', { name: 'theme-color', content: '#2563eb' }],
    ['meta', { property: 'og:title', content: 'gallery — archive Yandex Images or run them as a website' }],
    ['meta', { property: 'og:image', content: `${base}gallery.png` }],
  ],
  themeConfig: {
    logo: { src: '/logo.svg', alt: '' },
    nav: [
      { text: 'Guide', link: '/guide/getting-started', activeMatch: '/guide/' },
      { text: 'Reference', link: '/reference/cli', activeMatch: '/reference/' },
      { text: 'crates.io', link: 'https://crates.io/crates/gallery' },
    ],
    sidebar: [
      {
        text: 'Start here',
        items: [
          { text: 'Getting started', link: '/guide/getting-started' },
          { text: 'Choose an input', link: '/guide/inputs' },
          { text: 'Runs, limits, and resuming', link: '/guide/runs' },
          { text: 'Configuration', link: '/guide/configuration' },
        ],
      },
      {
        text: 'Folder archive',
        items: [
          { text: 'Offline gallery', link: '/guide/gallery' },
          { text: 'Similar images', link: '/guide/similar-images' },
          { text: 'Verification challenges', link: '/guide/verification' },
        ],
      },
      {
        text: 'Website',
        items: [
          { text: 'Site mode', link: '/guide/site' },
          { text: 'Deploy on a server', link: '/guide/deploy' },
          { text: 'Docker', link: '/guide/docker' },
          { text: 'Staff and moderation', link: '/guide/staff' },
          { text: 'Search engines', link: '/guide/seo' },
          { text: 'Languages', link: '/guide/i18n' },
          { text: 'Theming', link: '/guide/theming' },
          { text: 'Proxies', link: '/guide/proxies' },
          { text: 'AI text', link: '/guide/ai' },
          { text: 'Model evaluation', link: '/guide/evaluation' },
          { text: 'Agents and automation', link: '/guide/agents' },
        ],
      },
      {
        text: 'Reference',
        items: [
          { text: 'Command line', link: '/reference/cli' },
          { text: 'Configuration keys', link: '/reference/configuration' },
          { text: 'JSON API', link: '/reference/api' },
          { text: 'Archive format', link: '/reference/archive-format' },
          { text: 'Rust library', link: '/reference/library' },
        ],
      },
    ],
    socialLinks: [{ icon: 'github', link: repository }],
    search: { provider: 'local' },
    editLink: {
      pattern: `${repository}/edit/main/docs/:path`,
      text: 'Edit this page on GitHub',
    },
    outline: { level: [2, 3] },
    footer: {
      message:
        'Released under the MIT License. Not affiliated with or endorsed by Yandex LLC.',
    },
  },
})
