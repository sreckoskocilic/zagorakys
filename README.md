# Zagorakys

Converts comic archives to grayscale CBZ for Kobo Clara HD. Can also just shrink file size without converting. Has a built-in previewer.

Supports CBR, CBZ, RAR, ZIP, and PDF files.

## Install (Windows)

1. Go to [Releases](https://github.com/sreckoskocilic/zagorakys/releases)
2. Download the `.exe` installer
3. Run it. Windows will show a SmartScreen warning since the app isn't signed — click "More info" then "Run anyway"

## Run from source

Works on Windows, macOS, and Linux.

You'll need [Node.js](https://nodejs.org), the [Rust toolchain](https://rustup.rs), and the [Tauri system dependencies](https://tauri.app/start/prerequisites/) for your OS.

CBR/RAR extraction is built in (UnRAR library compiled into the app). For PDF rendering the app calls out to `mutool`:

- **Windows** — nothing to install, `mutool` ships bundled in `src-tauri/resources/`
- **macOS** — `brew install mupdf-tools`
- **Linux** — `apt install mupdf-tools` (or `poppler-utils` if you'd rather use `pdftoppm`)

Then:

```bash
npm install
npm run serve        # dev mode, hot reload
npm run tauri build  # release build, installer lands in src-tauri/target/release/bundle/
```

## How to use

1. Open the app
2. Pick a comic with **+ File**, or a folder with **+ Folder** for batch
3. Choose the mode and quality from the toolbar (Kobo Clara HD, Optimize, or PDF Optimize)
4. Hit convert
5. Output goes next to the original, or wherever you set the output folder, as `Name_converted.cbz` (Kobo) or `Name_optimized.cbz/.pdf` (Optimize). Existing files are never overwritten: a number is added instead (`Name_converted_1.cbz`), unless **Skip already converted** is on

Drag and drop works too — files or folders, straight onto the window.

After conversion the file opens in the previewer. Flip through, make sure it looks right, then transfer to your device.

You can also open any `.cbz` with **Open Book** to just preview without converting.

## Toolbar

- **Target** — Kobo Clara HD (grayscale CBZ, double pages split), Optimize (reduce size), or PDF Optimize (reduce PDF size)
- **Quality** — JPEG quality preset: Low (10), Standard (20), High (40), Maximum (80)

## Settings

- **Output Folder** — where converted files go (default: same as input)
- **Enhance contrast** — boost contrast for e-ink
- **Preserve color** — keep colors when optimizing (default: grayscale)
- **Skip already converted** — skip files that already have output in target folder
- **Skip low-res** — skip images below a minimum resolution
- **Hide device frame** — hide the bezel in the previewer
- **Max image size** — resize limit when optimizing PDFs (No resize, 1024px, 1500px, 2048px)
- **Theme** — Ember, Jade, Iris, or Rose
