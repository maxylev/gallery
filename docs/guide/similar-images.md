# Similar images

Any archived image can be used as a *seed*: `gallery` asks Yandex for similar
images, archives them into the same folder, and links them to the seed. Similar
images can be seeds too, so you can explore as deep as you like.

![The viewer with similar images](/similar.png)

## From the gallery

The offline gallery is read-only. In the viewer, use **Copy similar-images
command** (the copy button in the top bar, or in the information panel). It
always uses the image on screen, including one you reached through another
image’s similar results. Run the command from the archive folder, then refresh
the gallery.

## In the site

In [site mode](./site), staff open an image and choose **Find similar**, then
pick how many result pages to read and how many new images to save at most.
The results are added to the same gallery by a background job and appear while
it runs. From the command line:

```sh
gallery site similar --gallery foxes --image 3ffd93ff1a2b
```

`--image` is the image key (the first 12 hex digits of its SHA-256, shown in
its URL and by `gallery site gallery show`). The API equivalent is
`POST /api/v1/galleries/{slug}/items/{key}/similar`; see the
[API reference](../reference/api).

## Search by image

Start from a picture on your computer instead of an archived image.

- **In the site**, staff choose **Search by image** in the staff bar: drop,
  paste (<kbd>Ctrl</kbd>+<kbd>V</kbd>, <kbd>⌘</kbd>+<kbd>V</kbd> on a Mac) or
  choose a picture, or enter its web address (the server downloads it, only
  from public addresses). On the home page the picture starts a new gallery;
  inside a gallery it is added to that gallery. The same works from the
  command line and the API:

  ```sh
  gallery site upload fox.jpg --gallery foxes
  curl -H "Authorization: Bearer $TOKEN" -F file=@fox.jpg https://images.example.com/api/v1/uploads
  ```
- **In a folder archive:**

  ```sh
  gallery --similar-to-file fox.jpg --output foxes --offline --progress
  ```

The picture is stored in the archive like any other image (as `upload:<id>` in
the index), and the CLI prints its image ID before searching. It is uploaded
to Yandex the way the site’s “search by image” form does. JPEG, PNG, GIF, WebP, and BMP files up to `archive.max_image_mib` are accepted,
including large photos such as 4000×6000 or 108-megapixel camera files. A
picture larger than 1600 pixels per side or 4 MiB (and any BMP) is sent to
Yandex as a smaller JPEG copy with its orientation applied, which uploads faster
and searches just as well; the archive keeps the original untouched.
Later searches for the same picture upload it again, because it has no public
URL.

## From the command line

```sh
gallery --similar-to IMAGE_ID --output . --offline --progress --max-pages 2 --limit 100
```

`IMAGE_ID` is the 64-character SHA-256 shown under **I** in the viewer. Results
that are already in the archive are linked without another download. Add
`--config` to reuse your file rules.

## Where the results come from

1. **The image viewer.** If the image came from a text search, `gallery` opens it
   the way Yandex does when you click a result on that search page
   (`img_url=…&rpt=simage&text=…`), and follows the related images shown around
   and below it, loading more as a browser would while scrolling. These are
   usually the most relevant results.
2. **Reverse image search.** For an uploaded picture, the file is uploaded
   again. Otherwise, if the image has no search text (for example, it
   was itself found by reverse search), or the viewer shows no related images,
   `gallery` searches by the image’s URL instead (`/search?url=…`), with the
   page and image limits that are left. The progress output says when this
   happens.

The two methods return different images. Similar images found through the
viewer keep the original search text, so their own similar images use the
viewer too.

A verification challenge or rate limit stops the search rather than switching
methods. Pages loaded by the viewer count toward `--max-pages`; the fallback
always gets at least one page.

To use one specific page, pass its full URL — an image viewer URL copied from
the browser after clicking a result, or a dedicated similar-results URL:

```sh
gallery --similar-to IMAGE_ID '<Yandex viewer or similar-results URL>' \
  --output . --offline --progress
```

If verification is needed, follow [Verification challenges](./verification),
keeping `--similar-to` and the archive folder when you import a saved page.
