# Convert on Import

A plug-in for [Chromaforge](https://github.com/emmertex/chromaforge) that converts raw files to DNG
while an import prepares them. You pick which extensions are converted and by what: Chromaforge's
own DNG converter, or a DNG converter installed on the computer (DNGLab or Adobe DNG Converter).
The library then gets the DNG in place of the raw. If anything goes wrong, the original file is
imported as it is.

Licence: GPL-3.0-or-later (see `LICENSE`).

## What it does

For each file an import is about to read (the `beforeImport` hook):

1. If the file's extension is not in either list in the settings, the file imports as it is.
2. If the import adds files where they are (instead of copying or moving them into the library), the
   file imports as it is. A converted copy would sit in a scratch folder that is deleted after the
   import.
3. If this very raw (same name, size and modification time) was converted on an earlier import and
   its DNG is still in the library (not in Recently Deleted), the file is skipped. See
   [Importing the same card again](#importing-the-same-card-again).
4. Otherwise the file is converted into the import's scratch folder:
   - **built-in**: Chromaforge's own lossless DNG writer (`convert.toDng`). The app checks that the
     DNG decodes to the same raw data before it is used.
   - **external**: the converter chosen in the settings, run to its end (`program.run`). A non-zero
     exit code fails the conversion. The plug-in then checks its `out.dng` (a TIFF header, a
     `DNGVersion` tag, and a full-size image whose data lies wholly inside the file), so a
     converter that stopped halfway can't replace the original. On macOS, where Chromaforge starts
     Adobe DNG Converter with `open`, no exit code is reported, and this check is all there is. The
     DNG is copied out of the run folder with a verified copy.
5. If *Keep a copy of each original* is on, the original is copied (and checked) into the folder
   you chose. If the same file is already there (same name or a numbered name, same size, same
   first and last 64 KiB), nothing is copied. A different file is never overwritten: it gets a
   numbered name (`IMG_0001-2.CR3`).
6. The plug-in answers `{"replace": <dng>, "temporary": true}`. The import copies the DNG into the
   library and Chromaforge then deletes the scratch copy.

After each imported batch (the `afterImport` hook), every photo whose file has a listed extension
gets a read-only **DNG conversion** field (Metadata panel ▸ Plug-in fields): *Converted from
IMG_0001.CR3* or *Not converted:* and the reason. You can search for it, or build a smart album on
it (Rules ▸ Plug-in Fields), to find photos that were not converted before you wipe a card. If any
listed file imported unconverted, the import's report says how many. A short background task
writes the field values, so they appear a moment after the import.

The plug-in never touches the original file at the import's source.

### What a converted photo does not get

The import looks for an XMP sidecar and a companion JPEG beside the file it reads, which is now the
DNG in the scratch folder. So for a converted photo:

- an XMP sidecar beside the raw (`IMG_0001.xmp` or `IMG_0001.CR3.xmp`) is not read. Ratings,
  labels, keywords or edits made in another app are not imported with the DNG;
- a JPEG shot alongside the raw is not paired with it as its companion.

The plug-in can't copy these files itself: it can read the file being imported, not the files
beside it. If you need them, leave that extension out of the lists for that import.

### Importing the same card again

When a raw is converted, the plug-in records its file name, size and modification time against
the photo in its own data (stored next to the plug-in, per library, not in the catalog). On a later
import, a raw that matches a record whose photo is still in the library is skipped (the import's
result counts it under `skippedByPlugin`, and the log names the photo). It is not converted again,
and its original is not kept again. If you removed that photo from the library (Recently Deleted
or gone), the raw is converted again as new. Checking whether the photo is still there needs the
read-only catalog permission. Without it, or when the app can't answer (a command-line import),
the raw is converted again, as are raws that were moved by their first import (nothing is left
to re-import from) or that have no modification time.

## Settings

| Setting | Meaning |
|---|---|
| Convert with the built-in DNG converter | Extensions, comma-separated (`cr2, nef, arw`). Case and a leading dot don't matter. |
| Convert with the external converter | Extensions for the installed converter. If an extension is in both lists, the built-in converter is used. |
| External converter | `DNGLab` (Windows and Linux only: `dnglab convert <raw> <out.dng>`) or `Adobe DNG Converter` (macOS, Windows: `-c -d <folder> -o out.dng <raw>`). DNGLab is the default, so on macOS choose Adobe DNG Converter. Chromaforge can only name a macOS program by its app bundle, and DNGLab has none. |
| Keep a copy of each original raw that is converted | Off by default. When it is on and no folder is chosen, nothing is converted. Files are never converted without a copy you asked for. |
| Folder for the kept originals | A folder you choose on the Settings tab. Choosing it grants the plug-in read and write access to that folder only. |

Both lists are empty when the plug-in is installed, so it does nothing until you list extensions.

**Show Converter Setup…** (File ▸ Plug-ins ▸ Convert on Import) shows which extensions go to which
converter, whether the external converter is installed and allowed, where originals go, and what a
conversion does not carry over.

## Permissions

| Asked for | Why |
|---|---|
| Program **DNGLab** (`dnglab.exe` / `dnglab`), *may run during imports* | The external converter, when you choose it. This is a standing grant (`hooks: true`): once you allow it, it runs during every import, including watched folders and Auto Import, without asking again. |
| Program **Adobe DNG Converter** (`com.adobe.DNGConverter` / `Adobe DNG Converter.exe`), *may run during imports* | As above, for the other converter. Allow only the one you use. |
| Read the catalog (read-only) | Only to check whether the photo a raw became on an earlier import is still in the library, before skipping that raw on a re-import. |
| The folder you choose for kept originals (read and write) | Copying originals there. It is granted while it is chosen. Clearing the setting or revoking it takes it away. |

The plug-in asks for nothing else: no network, no catalog writes, no other folders. The file being
imported and the import's scratch folder are lent to it for that call. The imported files are lent
to its `afterImport` call for reading. Its own data (the *DNG conversion* field and the
re-import records) needs no permission.

Host features it needs (`requires`): `about`, `settings`, `programs`, `programRun`,
`beforeImport`, `afterImport`, `importFiles`, `convert`, `fsFiles`, `folderSettings`, `jobSpawn`.
A Chromaforge build that lacks any of them refuses to install the plug-in and names what is
missing.

## When something fails

An import is never failed by this plug-in. In each of these cases the original file imports
unchanged. A line in the plug-in's log (Plug-in Manager ▸ Convert on Import ▸ Log) says why, the
photo's *DNG conversion* field says *Not converted:* and the reason, and the import's report counts
it:

- the file is not a raw the built-in converter reads, or the app is too busy to convert it right
  now. During an import that runs on the session's thread, the converter waits up to 3 seconds for
  memory;
- the external converter is not installed or not allowed, exits with an error, makes no `out.dng`,
  or makes one that fails the check above;
- the DNG cannot be copied out of the converter's folder;
- *Keep a copy of each original* is on and no folder is chosen, or the copy fails (for example
  because the disk is full). The DNG is left in the scratch folder, which Chromaforge clears when
  the import ends;
- the import adds files where they are, or the app gave the import no scratch folder;
- the plug-in's settings could not be read.

Conversion time counts against the plug-in's per-call time budget (120 seconds). Very slow external
converters may hit it, and the file then imports unconverted.

**Known limitations:**

- Chromaforge does not yet tell a `beforeImport` hook whether the user started the import. Imports
  nobody started (a watched folder, Auto Import, tethering, a command-line or MCP import) are
  converted the same way as imports you start. A setting for "convert unattended imports" will
  follow when the host sends that.
- The DNG check catches a file that was cut short. It can't catch a converter that writes a
  complete but wrong DNG. If a DNG that passed the check still fails to import, the import reports
  that file as failed. It doesn't fall back to the original, so import that file again with its
  extension left out of the lists.

## Building

```sh
rustup target add wasm32-unknown-unknown
cargo test                                            # the plug-in's logic, natively
cargo build --release --target wasm32-unknown-unknown
```

Stamp the manifest into the module, sign it with your author key, and check it. Use the
`plugin-stamp` tool at the same Chromaforge rev as the `lcc-plugin-sdk` dependency in `Cargo.toml`:

```sh
cargo install --locked --git https://github.com/emmertex/chromaforge --rev <rev from Cargo.toml> plugin-stamp
plugin-stamp target/wasm32-unknown-unknown/release/chromaforge_convert_on_import.wasm -o dist/convert-on-import.wasm
plugin-stamp sign --key <author.key> dist/convert-on-import.wasm
plugin-stamp --check dist/convert-on-import.wasm
```

Install `dist/convert-on-import.wasm` from File ▸ Plug-ins ▸ Plug-in Manager… ▸ Install…, or with
`chromaforge-cli commands plugin.install '{"path": "…"}'`.

CI (`.github/workflows/build.yml`) checks formatting, runs clippy and the tests, builds the
module, stamps it and runs `plugin-stamp --check`. Signing happens on the maintainer's machine. The
secret key is never in this repository.
