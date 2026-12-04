# Offline gallery

With `--offline`, every run writes `index.html` next to `index.json`. Open it
directly from disk; it needs no server and loads nothing from the internet.
Keep it together with `index.json`, `images/`, and `review/` when you move the
archive. The page is read-only: to create galleries and curate them in a
browser, use [site mode](./site), which can also
[import](./site#folders-and-galleries) a folder archive.

![The offline gallery](/gallery.png)

## Grid

- **Status:** All, Kept, In review, or Discarded. Discarded entries have no
  file and appear as placeholders.
- **Filter:** type to match the title, site, page text, URL, format, or image
  ID. The **All shapes** menu narrows to landscape, portrait, square,
  animated, or images that have similar images. When the images carry
  [AI tags](./ai), a **Tag** menu appears too.
- **Sort:** newest first (default), oldest first, largest dimensions, largest
  files, or most similar images.
- Each tile shows its pixel size, like `1024×768`. A stack badge with a number
  marks images with saved similar images.
- Large archives load in batches of 200 as you scroll.

## Viewer

Click an image to open it in the viewer. Photos fit the screen without
cropping by default; small images are enlarged at most 2× so they stay sharp.

**Inner Zoom:** Hover over a photo that's been scaled down to see the original
at full resolution inside the same frame. Move the pointer to inspect different
parts of the image, or move it off the photo to return to the fitted view.

| Key or gesture | Action |
| --- | --- |
| <kbd>←</kbd> <kbd>→</kbd>, swipe | Previous or next image |
| <kbd>Home</kbd> <kbd>End</kbd> | First or last image |
| <kbd>↓</kbd> | Open the similar images of this image |
| <kbd>↑</kbd> | Back to the image they belong to |
| <kbd>I</kbd> | Image information: size, format, description and tags, the page text, alt text, source page, and original URL |
| <kbd>Esc</kbd>, click outside the photo | Close (or go back one level) |

The thumbnail strip keeps the current image centered. The top bar opens the
**source page** (the web page that showed the picture), downloads the
original, or copies the
[similar-images command](./similar-images#from-the-command-line). Pictures
with [AI text](./ai) show their AI title, description, tags, and alt text in the
information panel.

## Similar images

See [Similar images](./similar-images) for how they are found. In the gallery:

- Press <kbd>↓</kbd> (or **Similar images**) to browse them, and <kbd>↓</kbd>
  again for *their* similar images. The thumbnails at the top left jump back to
  any earlier image.
- When the open image was found as a similar result of another image, a small
  **Similar to** card in the bottom-left corner shows that original. Click it to
  open it.
- The grid icon next to **Similar images** shows them in the main grid, with a
  chip to return to all images.

## Themes

The sun, moon, and monitor buttons in the header switch between light, dark,
and system themes. **System** follows your operating system and is the default.
The choice is remembered by the browser.

## Links and refresh

The URL fragment records the open image, how you reached it, and the active
filters, so refreshing or sharing the link reopens the same view. Opening the
viewer and going into similar images add browser history entries; moving
within one level does not.

## Rebuild the gallery

Regenerate a missing or outdated gallery from the existing index, without
network requests:

```sh
gallery --render-existing --output nature
```
