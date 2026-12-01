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
3. Otherwise the file is converted into the import's scratch folder:
   - **built-in**: Chromaforge's own lossless DNG writer (`convert.toDng`). The app checks that the
     DNG decodes to the same raw data before it is used.
   - **external**: the converter chosen in the settings, run to its end (`program.run`). Its
     `out.dng` is copied out of the run folder with a verified copy.
4. If *Keep a copy of each original* is on, the original is copied (and checked) into the folder
   you chose. An existing file there is never overwritten: a second copy gets a numbered name
   (`IMG_0001-2.CR3`).
5. The plug-in answers `{"replace": <dng>, "temporary": true}`. The import copies the DNG into the
   library and Chromaforge then deletes the scratch copy.

The plug-in never touches the original file at the import's source.

## Settings

| Setting | Meaning |
|---|---|
| Convert with the built-in DNG converter | Extensions, comma-separated (`cr2, nef, arw`). Case and a leading dot don't matter. |
| Convert with the external converter | Extensions for the installed converter. If an extension is in both lists, the built-in converter is used. |
| External converter | `DNGLab` (Windows, Linux: `dnglab convert <raw> <out.dng>`) or `Adobe DNG Converter` (macOS, Windows: `-c -d <folder> -o out.dng <raw>`). |
| Keep a copy of each original raw that is converted | Off by default. When it is on and no folder is chosen, nothing is converted. Files are never converted without a copy you asked for. |
| Folder for the kept originals | A folder you choose on the Settings tab. Choosing it grants the plug-in read and write access to that folder only. |

Both lists are empty when the plug-in is installed, so it does nothing until you list extensions.

**Show Converter Setup…** (File ▸ Plug-ins ▸ Convert on Import) shows which extensions go to which
converter, whether the external converter is installed and allowed, and where originals go.

## Permissions

| Asked for | Why |
|---|---|
| Program **DNGLab** (`dnglab.exe` / `dnglab`), *may run during imports* | The external converter, when you choose it. This is a standing grant (`hooks: true`): once you allow it, it runs during every import, including watched folders and Auto Import, without asking again. |
| Program **Adobe DNG Converter** (`com.adobe.DNGConverter` / `Adobe DNG Converter.exe`), *may run during imports* | As above, for the other converter. Allow only the one you use. |
| The folder you choose for kept originals (read and write) | Copying originals there. It is granted while it is chosen. Clearing the setting or revoking it takes it away. |

The plug-in asks for nothing else: no network, no catalog access, no other folders. The file being
imported and the import's scratch folder are lent to it for that call only.

Host features it needs (`requires`): `about`, `settings`, `programs`, `programRun`,
`beforeImport`, `importFiles`, `convert`, `fsFiles`, `folderSettings`. A Chromaforge build that
lacks any of them refuses to install the plug-in and names what is missing.

## When something fails

An import is never failed by this plug-in. In each of these cases the original file imports
unchanged, and a line in the plug-in's log (Plug-in Manager ▸ Convert on Import ▸ Log) says why:

- the file is not a raw the built-in converter reads, or the app is too busy to convert it right
  now. During an import that runs on the session's thread, the converter waits up to 3 seconds for
  memory;
- the external converter is not installed or not allowed, exits with an error, or makes no
  `out.dng`;
- the DNG cannot be copied out of the converter's folder;
- *Keep a copy of each original* is on and no folder is chosen, or the copy fails (for example
  because the disk is full). The DNG is then thrown away;
- the import adds files where they are, or the app gave the import no scratch folder;
- the plug-in's settings could not be read.

Conversion time counts against the plug-in's per-call time budget (120 seconds). Very slow external
converters may hit it, and the file then imports unconverted.

**Known limitation:** Chromaforge does not yet tell a `beforeImport` hook whether the user started
the import. Imports nobody started (a watched folder, Auto Import, tethering) are converted the same
way as imports you start. A setting for "convert unattended imports" will follow when the host
sends that.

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
