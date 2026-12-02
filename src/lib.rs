//! Convert on Import: a Chromaforge plug-in that converts raw files to DNG while an import
//! prepares them.
//!
//! - **Settings** map extensions to a converter: those listed under *built-in* go through the
//!   app's own DNG converter (`convert.toDng`), those listed under *external* through the
//!   installed converter chosen in *External converter* (DNGLab or Adobe DNG Converter, declared
//!   with `"hooks": true` so they may run during imports, `program.run`). *Keep a copy of each
//!   original* copies the raw into a folder the user chooses before the DNG replaces it. *Convert
//!   unattended imports too* decides whether imports nobody is there for (the host's `attended`
//!   is `false`: Auto Import, watched folders, tethering, imports agents or plug-ins start) are
//!   converted.
//! - **`beforeImport`**: a listed file in an import that copies or moves is converted into the
//!   import's scratch folder (`tmpDir`) and the reply `{"replace": dng, "temporary": true}` imports
//!   the DNG instead; the host deletes it once the library has its copy, and takes the raw's XMP
//!   sidecar and companion JPEG along with it. An external converter's DNG is checked first (a
//!   TIFF/DNG whose raw image data lies inside the file). A raw this plug-in converted before,
//!   whose DNG is still in the library, is skipped (`{"skip": true}`), so a re-import neither
//!   converts nor keeps it again. Anything else, and every failure, imports the original as it
//!   is: the reason goes to the plug-in's log and is noted for `afterImport`. A conversion is
//!   noted too (the DNG's name, the log line, a kept original's path), not yet logged: only the
//!   host knows whether the DNG was imported.
//! - **`afterImport`**: marks every imported photo whose file has a listed extension in the
//!   read-only *DNG conversion* field ("Converted from IMG_1.CR2" or "Not converted: why"). A
//!   photo whose `replacedFrom` is the raw and whose file is this plug-in's DNG was converted: the
//!   conversion is logged now, and the original (name, size, modification time → the photo) is
//!   recorded in the plug-in's namespace for the re-import check. A raw whose DNG was not imported
//!   after all (it failed to import, `replacementFailed`, or a later plug-in passed it over) is
//!   "Not converted", and the copy of its original kept for that conversion is removed. The
//!   message says how many were not converted. The field values are written by the plug-in's job
//!   handler, so the app shows them when it ends.
//! - **Show Converter Setup…** (menu command): says which extensions go where, whether the
//!   external converter is installed and allowed, and what a conversion does not carry over.
//!
//! Every call runs in a fresh instance, so nothing is kept between calls except the namespace
//! records above. No code path panics: malformed settings, requests or files fall back to "import
//! the original".

#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo,
        clippy::unreachable,
        clippy::indexing_slicing
    )
)]

use lcc_plugin_sdk::serde_json::{Value, json};
use lcc_plugin_sdk::{
    ImportOrigin, Request, export_plugin, host, imported_from, job, replace_with,
};

/// The manifest; `version`, `description`, `author`, `homepage`, `repository` and `license` come
/// from `Cargo.toml` (`export_plugin!(package: …)`).
const MANIFEST: &str = r#"{
  "id": "io.github.emmertex.convert-on-import",
  "name": "Convert on Import",
  "requires": ["about", "settings", "programs", "programRun", "beforeImport", "afterImport",
               "importFiles", "convert", "fsFiles", "folderSettings", "jobSpawn"],
  "permissions": {
    "catalog": true,
    "programs": [
      {"id": "dnglab", "name": "DNGLab", "windowsExe": "dnglab.exe", "linuxExe": "dnglab", "hooks": true},
      {"id": "adobe-dng-converter", "name": "Adobe DNG Converter", "macBundleIds": ["com.adobe.DNGConverter"],
       "windowsExe": "Adobe DNG Converter.exe", "hooks": true}
    ]
  },
  "settings": [
    {"key": "builtinExtensions", "label": "Convert with the built-in DNG converter (extensions, comma-separated, e.g. cr2, nef)", "type": "text", "default": ""},
    {"key": "externalExtensions", "label": "Convert with the external converter (extensions, comma-separated)", "type": "text", "default": ""},
    {"key": "externalConverter", "label": "External converter (DNGLab: Windows and Linux only)", "type": "choice", "options": ["DNGLab", "Adobe DNG Converter"], "default": "DNGLab"},
    {"key": "convertUnattended", "label": "Convert unattended imports too (Auto Import, watched folders, tethering, imports agents or plug-ins start)", "type": "bool", "default": false},
    {"key": "keepOriginal", "label": "Keep a copy of each original raw that is converted", "type": "bool", "default": false},
    {"key": "originalsFolder", "label": "Folder for the kept originals", "type": "folder", "write": true}
  ],
  "hooks": {"beforeImport": true, "afterImport": true, "job": true},
  "metadataFields": [{"key": "dngConversion", "label": "DNG conversion", "type": "text", "readOnly": true}],
  "commands": [{"id": "setup", "label": "Show Converter Setup…"}]
}"#;

/// The file name an external converter writes in its run folder.
const PROGRAM_OUT: &str = "out.dng";
/// How many numbered names (`IMG_1-2.dng`, …) are tried before giving up.
const MAX_NAME_TRIES: u32 = 1000;
/// The read-only metadata field marking each listed file's outcome.
const FIELD: &str = "dngConversion";
/// Field values the job handler writes per call.
const FIELDS_PER_CALL: usize = 200;
/// Bytes compared at each end of two files to tell whether a kept original is already there.
const SAME_FILE_PROBE: u64 = 64 * 1024;
/// Where DNGLab runs: the manifest has no way to name a macOS command-line program.
const DNGLAB_MAC_HINT: &str =
    "DNGLab can only be started on Windows and Linux; on macOS choose Adobe DNG Converter";

/// An installed converter the manifest declares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Program {
    DngLab,
    Adobe,
}

impl Program {
    /// The program's id in the manifest.
    fn id(self) -> &'static str {
        match self {
            Program::DngLab => "dnglab",
            Program::Adobe => "adobe-dng-converter",
        }
    }

    /// As the user sees it (and the *External converter* setting names it).
    fn name(self) -> &'static str {
        match self {
            Program::DngLab => "DNGLab",
            Program::Adobe => "Adobe DNG Converter",
        }
    }

    /// The *External converter* setting's value; anything unknown is DNGLab, the default.
    fn from_setting(value: &str) -> Self {
        if value == Program::Adobe.name() {
            Program::Adobe
        } else {
            Program::DngLab
        }
    }

    /// The arguments converting `input` to `{tmpDir}/out.dng` (the host puts the run's folder in
    /// place of `{tmpDir}`).
    fn args(self, input: &str) -> Vec<String> {
        match self {
            Program::DngLab => vec![
                "convert".into(),
                input.into(),
                format!("{{tmpDir}}/{PROGRAM_OUT}"),
            ],
            Program::Adobe => vec![
                "-c".into(),
                "-d".into(),
                "{tmpDir}".into(),
                "-o".into(),
                PROGRAM_OUT.into(),
                input.into(),
            ],
        }
    }
}

/// Which converter handles a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Converter {
    BuiltIn,
    External(Program),
}

/// The plug-in's settings, read leniently: a value of the wrong kind counts as unset.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Settings {
    builtin: Vec<String>,
    external: Vec<String>,
    program: Program,
    /// Convert in imports nobody is there for (`attended: false`) too.
    unattended: bool,
    keep_original: bool,
    /// The chosen folder for kept originals; empty while none is chosen.
    originals: String,
}

impl Settings {
    fn from_value(v: &Value) -> Self {
        let text = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("");
        let flag = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
        Settings {
            builtin: parse_extensions(text("builtinExtensions")),
            external: parse_extensions(text("externalExtensions")),
            program: Program::from_setting(text("externalConverter")),
            unattended: flag("convertUnattended"),
            keep_original: flag("keepOriginal"),
            originals: text("originalsFolder").trim().to_string(),
        }
    }

    /// The converter for files with extension `ext` (lower case): the built-in one when both lists
    /// name it.
    fn converter_for(&self, ext: &str) -> Option<Converter> {
        if ext.is_empty() {
            None
        } else if self.builtin.iter().any(|e| e == ext) {
            Some(Converter::BuiltIn)
        } else if self.external.iter().any(|e| e == ext) {
            Some(Converter::External(self.program))
        } else {
            None
        }
    }

    /// Whether files at `path` are listed for conversion.
    fn lists(&self, path: &str) -> bool {
        self.converter_for(&ext_of(path)).is_some()
    }
}

/// A comma- (or space-) separated list of extensions, lower case, without dots; entries that
/// aren't plain letters and digits are dropped, and so are repeats.
fn parse_extensions(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for e in text.split([',', ' ', ';']) {
        let e = e.trim().trim_start_matches('.').to_ascii_lowercase();
        if !e.is_empty()
            && e.len() <= 16
            && e.chars().all(|c| c.is_ascii_alphanumeric())
            && !out.contains(&e)
        {
            out.push(e);
        }
    }
    out
}

/// The last component of `path` (either separator).
fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// A file name split into stem and extension, as written; a name with no extension (or only a
/// leading dot) has an empty one.
fn split_name(name: &str) -> (&str, &str) {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, ext),
        _ => (name, ""),
    }
}

/// The extension of `path`'s file name, lower case.
fn ext_of(path: &str) -> String {
    split_name(file_name(path)).1.to_ascii_lowercase()
}

/// `name` inside folder `dir` (a trailing separator on `dir` is dropped).
fn join(dir: &str, name: &str) -> String {
    format!("{}/{name}", dir.trim_end_matches(['/', '\\']))
}

/// The `n`th name tried for `stem.ext` in `dir`: `stem.ext`, then `stem-2.ext`, `stem-3.ext`, …
fn candidate(dir: &str, stem: &str, ext: &str, n: u32) -> String {
    let stem = if stem.is_empty() { "photo" } else { stem };
    let base = if n <= 1 {
        stem.to_string()
    } else {
        format!("{stem}-{n}")
    };
    if ext.is_empty() {
        join(dir, &base)
    } else {
        join(dir, &format!("{base}.{ext}"))
    }
}

/// The first of [`candidate`]'s names nothing is at (`taken` says whether something is).
fn first_free(
    dir: &str,
    stem: &str,
    ext: &str,
    taken: &mut dyn FnMut(&str) -> Result<bool, String>,
) -> Result<String, String> {
    for n in 1..=MAX_NAME_TRIES {
        let p = candidate(dir, stem, ext, n);
        if !taken(&p)? {
            return Ok(p);
        }
    }
    Err(format!("no free name for {stem}.{ext} in {dir}"))
}

/// Where a kept original goes ([`keep_slot`]).
#[derive(Clone, Debug, PartialEq, Eq)]
enum Slot {
    /// Nothing is at this name yet: copy it there.
    Free(String),
    /// The same file is already kept under this name: nothing to copy.
    Same(String),
}

/// What is at a name, for [`keep_slot`]: `None` for nothing, `Some(None)` for a folder,
/// `Some(Some(size))` for a file.
type At = Option<Option<u64>>;

/// The name an original `stem.ext` of `size` bytes is kept under in `dir`: the first of
/// [`candidate`]'s names that holds the same file already (`size` bytes, and `same` says the
/// contents match), else the first free one.
fn keep_slot(
    dir: &str,
    stem: &str,
    ext: &str,
    size: u64,
    at: &mut dyn FnMut(&str) -> Result<At, String>,
    same: &mut dyn FnMut(&str) -> Result<bool, String>,
) -> Result<Slot, String> {
    for n in 1..=MAX_NAME_TRIES {
        let p = candidate(dir, stem, ext, n);
        match at(&p)? {
            None => return Ok(Slot::Free(p)),
            Some(Some(s)) if s == size && same(&p)? => return Ok(Slot::Same(p)),
            Some(_) => {}
        }
    }
    Err(format!("no free name for {stem}.{ext} in {dir}"))
}

/// FNV-1a (64 bits) over `parts`, each followed by a zero byte.
fn fnv64(parts: &[&[u8]]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for b in part.iter().chain(std::iter::once(&0u8)) {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

/// The namespace record of a converted original: its file name (letter case ignored), size and
/// modification time. Holds `{"photo": id}`, the photo its DNG became.
fn original_key(name: &str, size: u64, mtime: i64) -> String {
    let name = name.to_lowercase();
    format!(
        "original:{:016x}",
        fnv64(&[
            name.as_bytes(),
            size.to_string().as_bytes(),
            mtime.to_string().as_bytes()
        ])
    )
}

/// The namespace record `beforeImport` leaves for `afterImport` about the file at `path`: `why`
/// it was not converted, or, once converted, `dng` (the replacement's file name), `done` (the log
/// line's tail) and `kept` (the original's copy this conversion made, if any).
fn pending_key(path: &str) -> String {
    format!("pending:{:016x}", fnv64(&[path.as_bytes()]))
}

/// The fields of a [`pending_key`] record.
const PENDING_FIELDS: [&str; 4] = ["why", "dng", "done", "kept"];

/// A [`pending_key`] record as `afterImport` reads it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Pending {
    why: Option<String>,
    dng: Option<String>,
    done: Option<String>,
    kept: Option<String>,
}

impl Pending {
    fn from_value(v: &Value) -> Self {
        let text = |k: &str| {
            v.get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        Pending {
            why: text("why"),
            dng: text("dng"),
            done: text("done"),
            kept: text("kept"),
        }
    }
}

/// Clears the [`pending_key`] record of `path` (best effort).
fn clear_pending(path: &str) {
    let key = pending_key(path);
    for f in PENDING_FIELDS {
        let _ = host::ns_set(&key, f, Value::Null);
    }
}

/// What to do with one file.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Plan {
    /// Import it as it is; `Some(why)` is logged and noted (a listed file that can't be converted
    /// here).
    Keep(Option<String>),
    /// Convert it, and copy the original into `keep_in` first when set.
    Convert {
        converter: Converter,
        keep_in: Option<String>,
    },
}

/// Decides what happens to `path` in an import of `mode` with scratch folder `tmp_dir`;
/// `attended` says whether someone started the import and is there for it.
fn plan(settings: &Settings, path: &str, mode: &str, attended: bool, tmp_dir: &str) -> Plan {
    let Some(converter) = settings.converter_for(&ext_of(path)) else {
        return Plan::Keep(None);
    };
    if !attended && !settings.unattended {
        return Plan::Keep(Some(
            "nobody started this import in the app, and \"Convert unattended imports too\" is off"
                .into(),
        ));
    }
    if mode != "copy" && mode != "move" {
        return Plan::Keep(Some(
            "the import adds files where they are, so it can't take a converted copy".into(),
        ));
    }
    if tmp_dir.trim().is_empty() {
        return Plan::Keep(Some("the app gave this import no scratch folder".into()));
    }
    let keep_in = if settings.keep_original {
        if settings.originals.is_empty() {
            return Plan::Keep(Some(
                "\"Keep a copy of each original\" is on but no folder is chosen for the originals"
                    .into(),
            ));
        }
        Some(settings.originals.clone())
    } else {
        None
    };
    Plan::Convert { converter, keep_in }
}

fn handle(req: &Request) -> Result<Value, String> {
    match req.hook() {
        "beforeImport" => Ok(before_import(req)),
        "afterImport" => after_import(req),
        "job" => write_fields(req),
        "command" if req.command() == "setup" => setup(),
        other => Err(format!("unsupported request {other}")),
    }
}

/// Logs why `path` imports unconverted and notes it for `afterImport` (best effort).
fn not_converted(path: &str, why: &str) -> Value {
    host::log(&format!(
        "{path}: not converted, the original imports ({why})"
    ));
    clear_pending(path);
    let _ = host::ns_set(&pending_key(path), "why", json!(why));
    json!({})
}

/// A conversion `beforeImport` made: what `afterImport` needs once the host imported the DNG (or
/// didn't).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Converted {
    /// The DNG in the scratch folder.
    dng: String,
    /// The log line's tail: "with the built-in converter; original kept as …".
    done: String,
    /// The copy of the original this conversion made (not one kept before).
    kept: Option<String>,
}

/// Converts a listed raw and imports the DNG instead; any failure imports the original.
fn before_import(req: &Request) -> Value {
    let path = req.path();
    let settings = match host::settings() {
        Ok(v) => Settings::from_value(&v),
        Err(e) => {
            host::log(&format!(
                "{path}: kept, the settings could not be read ({e})"
            ));
            return json!({});
        }
    };
    match plan(
        &settings,
        path,
        req.import_mode(),
        req.attended(),
        req.tmp_dir(),
    ) {
        Plan::Keep(None) => json!({}),
        Plan::Keep(Some(why)) => not_converted(path, &why),
        Plan::Convert { converter, keep_in } => {
            if let Some(photo) = converted_before(path) {
                host::log(&format!(
                    "{path}: skipped, converted on an earlier import and still in the library (photo {photo})"
                ));
                return json!({"skip": true});
            }
            match convert(path, req.tmp_dir(), converter, keep_in.as_deref()) {
                Ok(c) => {
                    // logged by afterImport, once the host has imported the DNG in its place
                    clear_pending(path);
                    let key = pending_key(path);
                    let _ = host::ns_set(&key, "dng", json!(file_name(&c.dng)));
                    let _ = host::ns_set(&key, "done", json!(c.done));
                    if let Some(k) = &c.kept {
                        let _ = host::ns_set(&key, "kept", json!(k));
                    }
                    replace_with(&c.dng, true)
                }
                Err(e) => not_converted(path, &e),
            }
        }
    }
}

/// The photo (still in the library, not in Recently Deleted) that an earlier import of this very
/// original became; `None` when there is none or it can't be told (the file is then converted).
fn converted_before(path: &str) -> Option<String> {
    let st = host::stat(path).ok()??;
    let key = original_key(file_name(path), st.size, st.mtime?);
    let rec = host::ns_get(&key).ok()?;
    let photo = rec.get("photo")?.as_str()?.to_string();
    if photo.is_empty() || !photo.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let p = host::call("photo.inspect", json!({ "id": photo })).ok()?;
    let flag = |k: &str| p.get(k).and_then(Value::as_bool).unwrap_or(false);
    if flag("deleted") || flag("local") {
        return None;
    }
    Some(photo)
}

/// Converts `path` into `tmp` and keeps the original in `keep_in` when asked. A DNG made before
/// a failure stays in `tmp`, which the host clears when the import ends (`fs.remove` can't reach
/// into it).
fn convert(
    path: &str,
    tmp: &str,
    converter: Converter,
    keep_in: Option<&str>,
) -> Result<Converted, String> {
    let (stem, _) = split_name(file_name(path));
    let out = first_free(tmp, stem, "dng", &mut |p| Ok(host::stat(p)?.is_some()))?;
    let note = match converter {
        Converter::BuiltIn => {
            host::convert_to_dng(path, &out)?;
            String::new()
        }
        Converter::External(program) => run_program(program, path, &out)?,
    };
    let kept = match keep_in {
        Some(folder) => Some(
            keep_original(path, folder)
                .map_err(|e| format!("the original could not be kept ({e})"))?,
        ),
        None => None,
    };
    let by = match converter {
        Converter::BuiltIn => "the built-in converter".to_string(),
        Converter::External(p) => p.name().to_string(),
    };
    let (kept_note, kept) = match kept {
        Some(Slot::Free(k)) => (format!("; original kept as {k}"), Some(k)),
        Some(Slot::Same(k)) => (format!("; original already kept as {k}"), None),
        None => (String::new(), None),
    };
    Ok(Converted {
        dng: out,
        done: format!("with {by}{note}{kept_note}"),
        kept,
    })
}

/// Runs `program` on `path` to its end, checks the DNG it made and copies it to `out`. → a note
/// for the log (an exit code the host could not tell).
fn run_program(program: Program, path: &str, out: &str) -> Result<String, String> {
    let args = program.args(path);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let ran = host::program_run(program.id(), &refs, json!({}), None).map_err(|e| {
        if program == Program::DngLab {
            format!("{e}; {DNGLAB_MAC_HINT}")
        } else {
            e
        }
    })?;
    let note = match ran.get("code").and_then(Value::as_i64) {
        Some(0) => String::new(),
        Some(code) => return Err(format!("{} exited with {code}", program.name())),
        None => format!(
            " ({} gave no exit code; its DNG was checked)",
            program.name()
        ),
    };
    let dir = ran
        .get("tmpDir")
        .and_then(Value::as_str)
        .filter(|d| !d.is_empty())
        .ok_or("the converter's run folder is unknown")?;
    let made = join(dir, PROGRAM_OUT);
    let size = match host::stat(&made)? {
        Some(s) if !s.dir && s.size > 0 => s.size,
        _ => return Err(format!("{} made no DNG", program.name())),
    };
    check_dng(size, &mut |offset, length| {
        host::read(&made, offset, length).map(|c| c.data)
    })
    .map_err(|e| format!("{}'s DNG is not usable: {e}", program.name()))?;
    // the run's folder is deleted when this call ends: copy the DNG out now (verified)
    host::copy(&made, out, None, false)?;
    Ok(note)
}

/// Copies the original at `path` into `folder` under a free name, unless the same file is kept
/// there already; → where it is.
fn keep_original(path: &str, folder: &str) -> Result<Slot, String> {
    let (stem, ext) = split_name(file_name(path));
    let size = host::stat(path)?.ok_or("the original is gone")?.size;
    let slot = keep_slot(
        folder,
        stem,
        ext,
        size,
        &mut |p| Ok(host::stat(p)?.map(|s| (!s.dir).then_some(s.size))),
        &mut |p| same_ends(path, p, size),
    )?;
    if let Slot::Free(dest) = &slot {
        host::copy(path, dest, None, false)?;
    }
    Ok(slot)
}

/// Whether files `a` and `b`, both `size` bytes, have the same first and last
/// [`SAME_FILE_PROBE`] bytes (a raw's header holds its capture time and camera serial).
fn same_ends(a: &str, b: &str, size: u64) -> Result<bool, String> {
    let n = size.min(SAME_FILE_PROBE);
    for offset in [0, size.saturating_sub(n)] {
        if host::read(a, offset, n)?.data != host::read(b, offset, n)?.data {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The smallest file accepted as an external converter's DNG.
const MIN_DNG_BYTES: u64 = 4096;
/// IFDs, entries per IFD and values per array a DNG check reads at most.
const MAX_IFDS: usize = 64;
const MAX_ENTRIES: u64 = 1024;
const MAX_VALUES: u64 = 1 << 20;

/// The TIFF tags the check reads.
const TAG_SUBFILE_TYPE: u16 = 0x00FE;
const TAG_STRIP_OFFSETS: u16 = 0x0111;
const TAG_STRIP_BYTES: u16 = 0x0117;
const TAG_TILE_OFFSETS: u16 = 0x0144;
const TAG_TILE_BYTES: u16 = 0x0145;
const TAG_SUB_IFDS: u16 = 0x014A;
const TAG_DNG_VERSION: u16 = 0xC612;

/// Reads TIFF numbers in the file's byte order.
#[derive(Clone, Copy)]
struct Endian(bool);

impl Endian {
    fn u16(self, b: &[u8], i: usize) -> Option<u16> {
        let s: [u8; 2] = b.get(i..i.checked_add(2)?)?.try_into().ok()?;
        Some(if self.0 {
            u16::from_le_bytes(s)
        } else {
            u16::from_be_bytes(s)
        })
    }

    fn u32(self, b: &[u8], i: usize) -> Option<u32> {
        let s: [u8; 4] = b.get(i..i.checked_add(4)?)?.try_into().ok()?;
        Some(if self.0 {
            u32::from_le_bytes(s)
        } else {
            u32::from_be_bytes(s)
        })
    }
}

/// Exactly `length` bytes at `offset` of a file of `size` bytes, through `read`, which may return
/// fewer bytes than asked.
fn read_exact(
    size: u64,
    read: &mut dyn FnMut(u64, u64) -> Result<Vec<u8>, String>,
    offset: u64,
    length: u64,
) -> Result<Vec<u8>, String> {
    let end = offset
        .checked_add(length)
        .filter(|e| *e <= size)
        .ok_or_else(|| format!("data at {offset}+{length} is past the end ({size} bytes)"))?;
    let want = usize::try_from(length).map_err(|_| "too large".to_string())?;
    let mut out = Vec::new();
    while out.len() < want {
        let at = offset.saturating_add(out.len() as u64);
        let chunk = read(at, end.saturating_sub(at))?;
        if chunk.is_empty() {
            return Err(format!("the file ends before byte {end}"));
        }
        out.extend_from_slice(&chunk);
    }
    out.truncate(want);
    Ok(out)
}

/// Checks that a file of `size` bytes, read through `read(offset, length)`, is a DNG whose raw
/// image data lies inside it: a TIFF header, `DNGVersion` in the first IFD, and an IFD of the full
/// image (`NewSubFileType` 0) with strips or tiles, every one of them ending within the file. A
/// converter that stopped halfway leaves a file that fails here. The file is hostile input:
/// every offset and count is checked, and the walk is bounded.
fn check_dng(
    size: u64,
    read: &mut dyn FnMut(u64, u64) -> Result<Vec<u8>, String>,
) -> Result<(), String> {
    if size < MIN_DNG_BYTES {
        return Err(format!("only {size} bytes"));
    }
    let head = read_exact(size, read, 0, 8)?;
    let en = match head.get(0..4) {
        Some([b'I', b'I', 42, 0]) => Endian(true),
        Some([b'M', b'M', 0, 42]) => Endian(false),
        _ => return Err("no TIFF header".into()),
    };
    let first = u64::from(en.u32(&head, 4).ok_or("short header")?);
    // (offset, depth): depth 0 is the main chain, 1 and 2 SubIFDs
    let mut queue: Vec<(u64, u8)> = vec![(first, 0)];
    let mut seen: Vec<u64> = Vec::new();
    let mut raw_found = false;
    while let Some((at, depth)) = queue.pop() {
        if at == 0 || seen.contains(&at) {
            continue;
        }
        if seen.len() >= MAX_IFDS {
            return Err("too many IFDs".into());
        }
        let is_first = seen.is_empty();
        seen.push(at);
        let count = u64::from(
            en.u16(&read_exact(size, read, at, 2)?, 0)
                .ok_or("short IFD")?,
        );
        if count == 0 || count > MAX_ENTRIES {
            return Err(format!("an IFD with {count} entries"));
        }
        let table = read_exact(
            size,
            read,
            at.saturating_add(2),
            count.saturating_mul(12).saturating_add(4),
        )?;
        let mut dng_version = false;
        let mut subfile = 0u64;
        let (mut offsets, mut bytes, mut tiles, mut tile_bytes) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for i in 0..count {
            let e = usize::try_from(i.saturating_mul(12)).map_err(|_| "too large".to_string())?;
            let short = || "short IFD entry".to_string();
            let tag = en.u16(&table, e).ok_or_else(short)?;
            let kind = en.u16(&table, e.saturating_add(2)).ok_or_else(short)?;
            let n = u64::from(en.u32(&table, e.saturating_add(4)).ok_or_else(short)?);
            if tag == TAG_DNG_VERSION {
                dng_version = true;
            }
            if !matches!(
                tag,
                TAG_SUBFILE_TYPE
                    | TAG_STRIP_OFFSETS
                    | TAG_STRIP_BYTES
                    | TAG_TILE_OFFSETS
                    | TAG_TILE_BYTES
                    | TAG_SUB_IFDS
            ) {
                continue;
            }
            let width: u64 = match kind {
                3 => 2,
                4 | 13 => 4,
                _ => return Err(format!("tag {tag:#06x} has type {kind}")),
            };
            if n > MAX_VALUES {
                return Err(format!("tag {tag:#06x} has {n} values"));
            }
            let total = n.saturating_mul(width);
            let inline = table
                .get(e.saturating_add(8)..e.saturating_add(12))
                .ok_or_else(short)?;
            let data = if total <= 4 {
                inline.to_vec()
            } else {
                let at = u64::from(en.u32(inline, 0).ok_or_else(short)?);
                read_exact(size, read, at, total)?
            };
            let mut values = Vec::new();
            for k in 0..n {
                let i = usize::try_from(k.saturating_mul(width))
                    .map_err(|_| "too large".to_string())?;
                let v = if width == 2 {
                    en.u16(&data, i).map(u64::from)
                } else {
                    en.u32(&data, i).map(u64::from)
                };
                values.push(v.ok_or_else(short)?);
            }
            match tag {
                TAG_SUBFILE_TYPE => subfile = values.first().copied().unwrap_or(1),
                TAG_STRIP_OFFSETS => offsets = values,
                TAG_STRIP_BYTES => bytes = values,
                TAG_TILE_OFFSETS => tiles = values,
                TAG_TILE_BYTES => tile_bytes = values,
                _ if depth < 2 => queue.extend(values.into_iter().map(|v| (v, depth + 1))),
                _ => {}
            }
        }
        if is_first && !dng_version {
            return Err("no DNGVersion tag: not a DNG".into());
        }
        let mut has_data = false;
        for (offs, lens) in [(&offsets, &bytes), (&tiles, &tile_bytes)] {
            if offs.is_empty() && lens.is_empty() {
                continue;
            }
            if offs.len() != lens.len() {
                return Err("image data offsets and sizes don't match".into());
            }
            for (o, l) in offs.iter().zip(lens.iter()) {
                if *l == 0 || o.checked_add(*l).is_none_or(|end| end > size) {
                    return Err(format!(
                        "image data at {o}+{l} is past the end ({size} bytes): cut short?"
                    ));
                }
            }
            has_data = true;
        }
        if has_data && subfile == 0 {
            raw_found = true;
        }
        if depth == 0 {
            let at_next =
                usize::try_from(count.saturating_mul(12)).map_err(|_| "too large".to_string())?;
            let next = en.u32(&table, at_next).ok_or("short IFD")?;
            queue.push((u64::from(next), 0));
        }
    }
    if raw_found {
        Ok(())
    } else {
        Err("no full-size image in it".into())
    }
}

/// What a conversion came to for one imported photo ([`outcome`]).
#[derive(Clone, Debug, PartialEq, Eq)]
enum Outcome {
    /// The host imported this plug-in's DNG in place of the raw.
    Converted,
    /// A listed file imported as it was; `why`, and whether this is news for the log (the DNG was
    /// made but not imported: `beforeImport` logged nothing).
    NotConverted { why: String, log: bool },
    /// Not a listed file (or another plug-in's replacement): nothing to say.
    Unlisted,
}

/// The file the import found for a photo imported from `origin`.
fn found(origin: &ImportOrigin) -> &str {
    origin.replaced_from.as_deref().unwrap_or(&origin.from)
}

/// The outcome for a photo imported from `origin`, by `settings`' lists and what `beforeImport`
/// noted about the file the import found.
fn outcome(settings: &Settings, origin: &ImportOrigin, pending: &Pending) -> Outcome {
    if !settings.lists(found(origin)) {
        return Outcome::Unlisted;
    }
    if origin.replaced_from.is_some() {
        let ours = match &pending.dng {
            Some(dng) => file_name(&origin.from).eq_ignore_ascii_case(dng),
            // no note at all (it could not be written): a DNG in its place is taken as ours
            None => pending.why.is_none() && ext_of(&origin.from) == "dng",
        };
        return if ours {
            Outcome::Converted
        } else if pending.dng.is_some() {
            Outcome::NotConverted {
                why: "another plug-in replaced its DNG".into(),
                log: true,
            }
        } else {
            Outcome::Unlisted
        };
    }
    match (&pending.dng, &origin.replacement_failed) {
        (Some(_), Some(_)) => Outcome::NotConverted {
            why: "its DNG failed to import, so the original was imported".into(),
            log: true,
        },
        (Some(_), None) => Outcome::NotConverted {
            why: "the import passed its DNG over and imported the original".into(),
            log: true,
        },
        (None, _) => Outcome::NotConverted {
            why: pending
                .why
                .clone()
                .unwrap_or_else(|| "see the plug-in's log".into()),
            log: false,
        },
    }
}

/// A photo's id as text, from its `photo.inspect` JSON.
fn photo_id(photo: &Value) -> Option<String> {
    match photo.get("id")? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// The message after an import where `n` listed files imported unconverted.
fn unconverted_message(n: usize) -> Option<String> {
    (n > 0).then(|| {
        format!(
            "Convert on Import: {n} listed raw file(s) imported unconverted. Their \"DNG conversion\" field says why; the plug-in's log has the details."
        )
    })
}

/// Marks the imported photos, records the converted originals, and says how many weren't.
fn after_import(req: &Request) -> Result<Value, String> {
    let settings = Settings::from_value(&host::settings()?);
    let mut fields: Vec<Value> = Vec::new();
    let mut unconverted = 0usize;
    for photo in req.imported() {
        let (Some(id), Some(origin)) = (photo_id(photo), imported_from(photo)) else {
            continue;
        };
        let original = found(&origin).to_string();
        if !settings.lists(&original) {
            continue;
        }
        let pending = host::ns_get(&pending_key(&original))
            .map(|v| Pending::from_value(&v))
            .unwrap_or_default();
        let result = outcome(&settings, &origin, &pending);
        clear_pending(&original);
        match &result {
            Outcome::Converted => {
                host::log(&format!(
                    "{original}: converted {}",
                    pending.done.as_deref().unwrap_or("to DNG")
                ));
                fields.push(json!([
                    id,
                    format!("Converted from {}", file_name(&original))
                ]));
                // the original is lent to this call (gone after a move: nothing to re-import then)
                if let Ok(Some(st)) = host::stat(&original)
                    && let Some(mtime) = st.mtime
                {
                    let key = original_key(file_name(&original), st.size, mtime);
                    if let Err(e) = host::ns_set(&key, "photo", json!(id)) {
                        host::log(&format!("{original}: not recorded as converted ({e})"));
                    }
                }
            }
            Outcome::NotConverted { why, log } => {
                if *log {
                    host::log(&format!("{original}: not converted, {why}"));
                }
                fields.push(json!([id, format!("Not converted: {why}")]));
                unconverted += 1;
            }
            Outcome::Unlisted => {}
        }
        // a copy kept for a conversion that didn't happen is not one the user asked for
        if result != Outcome::Converted
            && let Some(kept) = &pending.kept
        {
            match host::remove(kept) {
                Ok(()) => host::log(&format!(
                    "{original}: removed {kept}, the copy kept for the conversion that wasn't imported"
                )),
                Err(e) => host::log(&format!(
                    "{original}: {kept}, the copy kept for the conversion that wasn't imported, could not be removed ({e})"
                )),
            }
        }
    }
    if !fields.is_empty() {
        let n = fields.len();
        // the job's end makes the app show the values at once; failing that, write them now
        let label = format!("Mark DNG conversion of {n} photo(s)");
        if job::spawn(&label, json!({"fields": fields, "next": 0})).is_err() {
            for f in &fields {
                if let (Some(id), Some(v)) = (
                    f.get(0).and_then(Value::as_str),
                    f.get(1).and_then(Value::as_str),
                ) {
                    let _ = host::ns_set(id, FIELD, json!(v));
                }
            }
        }
    }
    Ok(match unconverted_message(unconverted) {
        Some(m) => json!({ "message": m }),
        None => json!({}),
    })
}

/// The job handler: writes the *DNG conversion* field values `afterImport` queued,
/// [`FIELDS_PER_CALL`] per call.
fn write_fields(req: &Request) -> Result<Value, String> {
    let state = req.state();
    let fields = state
        .get("fields")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let start = state
        .get("next")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(0);
    let total = fields.len() as u64;
    let mut next = start;
    for f in fields.iter().skip(start).take(FIELDS_PER_CALL) {
        if job::cancelled() {
            return Ok(json!({"message": format!("Stopped after {next} of {total} photos")}));
        }
        match (
            f.get(0).and_then(Value::as_str),
            f.get(1).and_then(Value::as_str),
        ) {
            (Some(id), Some(v)) => match host::ns_set(id, FIELD, json!(v)) {
                Ok(()) => job::item_done(),
                Err(e) => job::item_failed(&format!("photo {id}: {e}")),
            },
            _ => job::item_failed("an entry without a photo or a value"),
        }
        next += 1;
        job::progress(next as u64, total);
    }
    if next < fields.len() {
        return Ok(job::continue_with(json!({"fields": fields, "next": next})));
    }
    Ok(json!({}))
}

/// What the external converter's state is, from `program.list`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProgramState {
    granted: bool,
    installed: bool,
}

/// The setup summary *Show Converter Setup…* shows.
fn describe(s: &Settings, program: Option<ProgramState>) -> String {
    let list = |v: &[String]| {
        if v.is_empty() {
            "none".to_string()
        } else {
            v.join(", ")
        }
    };
    let external_only: Vec<String> = s
        .external
        .iter()
        .filter(|e| !s.builtin.contains(e))
        .cloned()
        .collect();
    let mut lines = vec![
        format!("Built-in DNG converter: {}", list(&s.builtin)),
        format!("{}: {}", s.program.name(), list(&external_only)),
    ];
    if external_only.len() < s.external.len() {
        lines.push("Extensions in both lists use the built-in converter.".into());
    }
    if !external_only.is_empty() {
        lines.push(match program {
            None => format!("{}: state unknown.", s.program.name()),
            Some(ProgramState {
                installed: false, ..
            }) if s.program == Program::DngLab => {
                format!("DNGLab is not installed: those files import unconverted. {DNGLAB_MAC_HINT}.")
            }
            Some(ProgramState {
                installed: false, ..
            }) => format!(
                "{} is not installed: those files import unconverted.",
                s.program.name()
            ),
            Some(ProgramState { granted: false, .. }) => format!(
                "{} is not allowed yet: allow it on this plug-in's Permissions tab, or those files import unconverted.",
                s.program.name()
            ),
            Some(_) => format!("{} is installed and allowed.", s.program.name()),
        });
    }
    lines.push(match (s.keep_original, s.originals.is_empty()) {
        (false, _) => "Originals are not kept.".into(),
        (true, true) => {
            "Keeping originals is on, but no folder is chosen: nothing is converted until one is."
                .into()
        }
        (true, false) => format!("Originals are copied to {}.", s.originals),
    });
    if s.builtin.is_empty() && external_only.is_empty() {
        lines.push("No extensions are listed, so nothing is converted.".into());
    }
    lines.push("Only imports that copy or move into the library are converted.".into());
    lines.push(if s.unattended {
        "Imports nobody started in the app (Auto Import, watched folders, tethering, imports agents or plug-ins start) are converted too.".into()
    } else {
        "Imports nobody started in the app (Auto Import, watched folders, tethering, imports agents or plug-ins start) are not converted.".into()
    });
    lines.push(
        "A converted photo keeps the XMP sidecar and the companion JPEG beside its raw.".into(),
    );
    lines.push(
        "A raw converted before whose DNG is still in the library is skipped on a re-import."
            .into(),
    );
    lines.join("\n")
}

/// The state of `program` in a `program.list` answer.
fn program_state(list: &Value, program: Program) -> Option<ProgramState> {
    let entry = list
        .as_array()?
        .iter()
        .find(|p| p.get("program").and_then(Value::as_str) == Some(program.id()))?;
    Some(ProgramState {
        granted: entry
            .get("granted")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        installed: entry
            .get("installed")
            .and_then(Value::as_array)
            .is_some_and(|i| !i.is_empty()),
    })
}

/// *Show Converter Setup…*
fn setup() -> Result<Value, String> {
    let settings = Settings::from_value(&host::settings()?);
    let state = host::program_list()
        .ok()
        .and_then(|l| program_state(&l, settings.program));
    Ok(json!({"message": describe(&settings, state)}))
}

export_plugin!(package: MANIFEST, handle);

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(builtin: &str, external: &str) -> Settings {
        Settings::from_value(&json!({"builtinExtensions": builtin, "externalExtensions": external}))
    }

    #[test]
    fn the_manifest_reads_and_names_every_feature_used() {
        let m: Value = lcc_plugin_sdk::serde_json::from_str(&lcc_plugin_sdk::with_package(
            MANIFEST,
            &lcc_plugin_sdk::package!(),
        ))
        .unwrap();
        let requires: Vec<&str> = m["requires"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        for f in [
            "about",
            "settings",
            "programs",
            "programRun",
            "beforeImport",
            "afterImport",
            "importFiles",
            "jobSpawn",
            "convert",
            "fsFiles",
            "folderSettings",
        ] {
            assert!(requires.contains(&f), "{f}");
        }
        assert_eq!(m["license"], "GPL-3.0-or-later");
        assert_eq!(m["hooks"]["afterImport"], true);
        assert_eq!(m["hooks"]["job"], true);
        assert_eq!(m["permissions"]["catalog"], true);
        assert_eq!(m["metadataFields"][0]["key"], FIELD);
        assert_eq!(m["metadataFields"][0]["readOnly"], true);
        let ids: Vec<&str> = m["permissions"]["programs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["id"].as_str().unwrap())
            .collect();
        for p in [Program::DngLab, Program::Adobe] {
            assert!(ids.contains(&p.id()));
        }
        let options = m["settings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["key"] == "externalConverter")
            .unwrap()["options"]
            .clone();
        for p in [Program::DngLab, Program::Adobe] {
            assert!(
                options.as_array().unwrap().iter().any(|o| o == p.name()),
                "{}",
                p.name()
            );
        }
    }

    #[test]
    fn extension_lists() {
        assert_eq!(
            parse_extensions(" .CR2, nef;arw  orf,, bad ext!,NEF"),
            vec!["cr2", "nef", "arw", "orf", "bad"]
        );
        assert!(parse_extensions("").is_empty());
        assert!(parse_extensions("..., ,é").is_empty());
        assert!(parse_extensions("averyveryverylongextension").is_empty());
    }

    #[test]
    fn names_and_paths() {
        assert_eq!(file_name("/a/b/IMG_1.CR2"), "IMG_1.CR2");
        assert_eq!(file_name("C:\\x\\IMG_1.NEF"), "IMG_1.NEF");
        assert_eq!(file_name("plain"), "plain");
        assert_eq!(split_name("IMG_1.CR2"), ("IMG_1", "CR2"));
        assert_eq!(split_name("a.b.Nef"), ("a.b", "Nef"));
        assert_eq!(split_name(".hidden"), (".hidden", ""));
        assert_eq!(split_name("noext"), ("noext", ""));
        assert_eq!(join("/tmp/x/", "a.dng"), "/tmp/x/a.dng");
        assert_eq!(join("C:\\t\\", "a.dng"), "C:\\t/a.dng");
        assert_eq!(join("/", "a"), "/a");
        assert_eq!(candidate("/t", "IMG", "dng", 1), "/t/IMG.dng");
        assert_eq!(candidate("/t", "IMG", "dng", 3), "/t/IMG-3.dng");
        assert_eq!(candidate("/t", "", "", 1), "/t/photo");
    }

    #[test]
    fn free_names_skip_taken_ones_and_give_up() {
        let taken = ["/t/IMG.dng", "/t/IMG-2.dng"];
        let got = first_free("/t", "IMG", "dng", &mut |p| Ok(taken.contains(&p))).unwrap();
        assert_eq!(got, "/t/IMG-3.dng");
        assert!(first_free("/t", "IMG", "dng", &mut |_| Ok(true)).is_err());
        assert_eq!(
            first_free("/t", "IMG", "dng", &mut |_| Err("no host".into())),
            Err("no host".into())
        );
    }

    #[test]
    fn settings_are_read_leniently() {
        let s = Settings::from_value(&json!({}));
        assert!(
            s.builtin.is_empty()
                && s.external.is_empty()
                && !s.keep_original
                && s.originals.is_empty()
        );
        assert_eq!(s.program, Program::DngLab);
        let s = Settings::from_value(
            &json!({"builtinExtensions": 5, "keepOriginal": "yes", "externalConverter": "Adobe DNG Converter",
            "originalsFolder": "  /arch  "}),
        );
        assert!(s.builtin.is_empty() && !s.keep_original && !s.unattended);
        assert_eq!(s.program, Program::Adobe);
        assert!(Settings::from_value(&json!({"convertUnattended": true})).unattended);
        assert_eq!(s.originals, "/arch");
        assert_eq!(
            Settings::from_value(&Value::Null),
            Settings::from_value(&json!({}))
        );
        assert_eq!(Program::from_setting("something else"), Program::DngLab);
    }

    #[test]
    fn extensions_map_to_converters() {
        let s = settings("cr2, nef", "nef, cr3");
        assert_eq!(s.converter_for("cr2"), Some(Converter::BuiltIn));
        assert_eq!(
            s.converter_for("nef"),
            Some(Converter::BuiltIn),
            "built-in wins when both list it"
        );
        assert_eq!(
            s.converter_for("cr3"),
            Some(Converter::External(Program::DngLab))
        );
        assert_eq!(s.converter_for("jpg"), None);
        assert_eq!(s.converter_for(""), None);
    }

    #[test]
    fn plans() {
        let s = settings("cr2", "cr3");
        assert_eq!(
            plan(&s, "/in/a.jpg", "copy", true, "/tmp"),
            Plan::Keep(None)
        );
        assert_eq!(
            plan(&s, "/in/noext", "copy", true, "/tmp"),
            Plan::Keep(None)
        );
        assert_eq!(
            plan(&s, "/in/a.CR2", "copy", true, "/tmp"),
            Plan::Convert {
                converter: Converter::BuiltIn,
                keep_in: None
            }
        );
        assert_eq!(
            plan(&s, "/in/a.cr3", "move", true, "/tmp"),
            Plan::Convert {
                converter: Converter::External(Program::DngLab),
                keep_in: None
            }
        );
        assert!(matches!(
            plan(&s, "/in/a.cr2", "add", true, "/tmp"),
            Plan::Keep(Some(_))
        ));
        assert!(matches!(
            plan(&s, "/in/a.cr2", "", true, "/tmp"),
            Plan::Keep(Some(_))
        ));
        assert!(matches!(
            plan(&s, "/in/a.cr2", "copy", true, " "),
            Plan::Keep(Some(_))
        ));

        let mut keep = s.clone();
        keep.keep_original = true;
        assert!(
            matches!(
                plan(&keep, "/in/a.cr2", "copy", true, "/tmp"),
                Plan::Keep(Some(_))
            ),
            "no folder chosen"
        );
        assert_eq!(
            plan(&keep, "/in/a.jpg", "copy", true, "/tmp"),
            Plan::Keep(None),
            "unlisted files stay silent"
        );
        keep.originals = "/arch".into();
        assert_eq!(
            plan(&keep, "/in/a.cr2", "copy", true, "/tmp"),
            Plan::Convert {
                converter: Converter::BuiltIn,
                keep_in: Some("/arch".into())
            }
        );
    }

    #[test]
    fn program_arguments_write_out_dng_in_the_run_folder() {
        assert_eq!(
            Program::DngLab.args("/in/a.cr3"),
            vec!["convert", "/in/a.cr3", "{tmpDir}/out.dng"]
        );
        assert_eq!(
            Program::Adobe.args("/in/a.cr3"),
            vec!["-c", "-d", "{tmpDir}", "-o", "out.dng", "/in/a.cr3"]
        );
    }

    #[test]
    fn program_state_from_the_list() {
        let list = json!([{"program": "dnglab", "granted": true, "installed": [{"path": "/usr/bin/dnglab"}]},
                          {"program": "adobe-dng-converter", "granted": false, "installed": []}]);
        assert_eq!(
            program_state(&list, Program::DngLab),
            Some(ProgramState {
                granted: true,
                installed: true
            })
        );
        assert_eq!(
            program_state(&list, Program::Adobe),
            Some(ProgramState {
                granted: false,
                installed: false
            })
        );
        assert_eq!(program_state(&json!({}), Program::DngLab), None);
        assert_eq!(
            program_state(&json!([{"program": 3}]), Program::DngLab),
            None
        );
    }

    #[test]
    fn setup_summary() {
        let text = describe(&settings("", ""), None);
        assert!(text.contains("nothing is converted"));
        let s = settings("cr2", "cr2, cr3");
        let text = describe(
            &s,
            Some(ProgramState {
                granted: false,
                installed: true,
            }),
        );
        assert!(text.contains("both lists") && text.contains("not allowed"));
        let text = describe(
            &s,
            Some(ProgramState {
                granted: true,
                installed: false,
            }),
        );
        assert!(text.contains("not installed"));
        let mut keep = s.clone();
        keep.keep_original = true;
        assert!(describe(&keep, None).contains("no folder is chosen"));
        assert!(describe(&keep, None).contains("are not converted"));
        keep.unattended = true;
        assert!(describe(&keep, None).contains("are converted too"));
    }

    #[test]
    fn kept_originals_are_not_copied_twice() {
        // (name, size) of what is in the folder; `same` says whose contents match
        let folder = [("/k/IMG.CR2", 10u64), ("/k/IMG-2.CR2", 20)];
        let mut at = |p: &str| Ok(folder.iter().find(|(n, _)| *n == p).map(|(_, s)| Some(*s)));
        // same name, same size, same contents: already kept
        assert_eq!(
            keep_slot("/k", "IMG", "CR2", 10, &mut at, &mut |_| Ok(true)),
            Ok(Slot::Same("/k/IMG.CR2".into()))
        );
        // a numbered copy that matches counts too
        assert_eq!(
            keep_slot("/k", "IMG", "CR2", 20, &mut at, &mut |p| Ok(
                p == "/k/IMG-2.CR2"
            )),
            Ok(Slot::Same("/k/IMG-2.CR2".into()))
        );
        // same size, other contents: a new numbered name
        assert_eq!(
            keep_slot("/k", "IMG", "CR2", 10, &mut at, &mut |_| Ok(false)),
            Ok(Slot::Free("/k/IMG-3.CR2".into()))
        );
        // a folder at the name is passed over
        let mut dir = |p: &str| Ok((p == "/k/IMG.CR2").then_some(None));
        assert_eq!(
            keep_slot("/k", "IMG", "CR2", 10, &mut dir, &mut |_| Ok(true)),
            Ok(Slot::Free("/k/IMG-2.CR2".into()))
        );
        assert!(
            keep_slot(
                "/k",
                "IMG",
                "CR2",
                1,
                &mut |_| Ok(Some(Some(2))),
                &mut |_| Ok(true)
            )
            .is_err()
        );
        assert!(
            keep_slot(
                "/k",
                "IMG",
                "CR2",
                1,
                &mut |_| Err("no host".into()),
                &mut |_| Ok(true)
            )
            .is_err()
        );
    }

    #[test]
    fn record_keys() {
        let a = original_key("IMG_1.CR2", 100, 5);
        assert_eq!(
            a,
            original_key("img_1.cr2", 100, 5),
            "letter case is ignored"
        );
        assert_ne!(a, original_key("IMG_1.CR2", 101, 5));
        assert_ne!(a, original_key("IMG_1.CR2", 100, 6));
        assert_ne!(a, original_key("IMG_2.CR2", 100, 5));
        assert!(a.starts_with("original:") && a.len() <= 128);
        assert_ne!(pending_key("/a/IMG_1.CR2"), pending_key("/b/IMG_1.CR2"));
        assert!(pending_key(&"x".repeat(10_000)).len() <= 128);
        // the parts are separated: ("ab", "c") is not ("a", "bc")
        assert_ne!(fnv64(&[b"ab", b"c"]), fnv64(&[b"a", b"bc"]));
    }

    /// A little-endian TIFF entry.
    fn entry(tag: u16, kind: u16, count: u32, value: u32) -> Vec<u8> {
        let mut e = Vec::new();
        e.extend_from_slice(&tag.to_le_bytes());
        e.extend_from_slice(&kind.to_le_bytes());
        e.extend_from_slice(&count.to_le_bytes());
        e.extend_from_slice(&value.to_le_bytes());
        e
    }

    /// A minimal little-endian DNG of `size` bytes: IFD0 (a thumbnail, NewSubFileType 1, with
    /// DNGVersion) with one SubIFD, the raw (NewSubFileType 0), whose strip is `strip_len` bytes
    /// at 1024.
    fn dng(size: usize, strip_len: u32) -> Vec<u8> {
        let mut f = vec![0u8; size];
        f[0..4].copy_from_slice(b"II\x2a\x00");
        f[4..8].copy_from_slice(&8u32.to_le_bytes());
        let mut ifd0 = 3u16.to_le_bytes().to_vec();
        ifd0.extend(entry(TAG_SUBFILE_TYPE, 4, 1, 1));
        ifd0.extend(entry(TAG_SUB_IFDS, 4, 1, 200));
        ifd0.extend(entry(TAG_DNG_VERSION, 1, 4, 0x0000_0401));
        ifd0.extend(0u32.to_le_bytes());
        f[8..8 + ifd0.len()].copy_from_slice(&ifd0);
        let mut raw = 3u16.to_le_bytes().to_vec();
        raw.extend(entry(TAG_SUBFILE_TYPE, 4, 1, 0));
        raw.extend(entry(TAG_STRIP_OFFSETS, 4, 1, 1024));
        raw.extend(entry(TAG_STRIP_BYTES, 4, 1, strip_len));
        raw.extend(0u32.to_le_bytes());
        f[200..200 + raw.len()].copy_from_slice(&raw);
        f
    }

    /// `check_dng` over `bytes`, read in pieces of at most `piece` bytes.
    fn check(bytes: &[u8], piece: u64) -> Result<(), String> {
        check_dng(bytes.len() as u64, &mut |o, l| {
            let o = o as usize;
            let end = (o + l.min(piece) as usize).min(bytes.len());
            Ok(bytes.get(o..end).unwrap_or_default().to_vec())
        })
    }

    #[test]
    fn external_dngs_are_checked() {
        let good = dng(8192, 4096);
        assert_eq!(check(&good, u64::MAX), Ok(()));
        assert_eq!(check(&good, 3), Ok(()), "short reads are read on");
        // the strip runs past the end: a converter that stopped halfway
        assert!(
            check(&dng(8192, 8000), u64::MAX)
                .unwrap_err()
                .contains("past the end")
        );
        // too small to be a raw's DNG
        assert!(check(&good[..100], u64::MAX).is_err());
        // not TIFF at all
        let mut bad = good.clone();
        bad[0] = b'X';
        assert!(check(&bad, u64::MAX).unwrap_err().contains("TIFF"));
        // a TIFF that isn't a DNG (the DNGVersion entry's tag becomes ImageWidth)
        let mut tiff = good.clone();
        tiff[8 + 2 + 24..8 + 2 + 26].copy_from_slice(&0x0100u16.to_le_bytes());
        assert!(check(&tiff, u64::MAX).unwrap_err().contains("DNGVersion"));
        // no raw image: the SubIFD is a second thumbnail
        let mut thumbs = good.clone();
        thumbs[200 + 2 + 8..200 + 2 + 12].copy_from_slice(&1u32.to_le_bytes());
        assert!(check(&thumbs, u64::MAX).unwrap_err().contains("full-size"));
        // a reader that fails, or gives nothing
        assert!(check_dng(8192, &mut |_, _| Err("gone".into())).is_err());
        assert!(check_dng(8192, &mut |_, _| Ok(Vec::new())).is_err());
    }

    #[test]
    fn hostile_dngs_never_panic() {
        // loops, offsets past the end, huge counts, bytes of the IFDs changed
        let good = dng(8192, 4096);
        let mut looped = good.clone();
        looped[200 + 2 + 36..200 + 2 + 40].copy_from_slice(&8u32.to_le_bytes());
        let _ = check(&looped, u64::MAX);
        let mut chain = good.clone();
        chain[8 + 2 + 36..8 + 2 + 40].copy_from_slice(&8u32.to_le_bytes());
        let _ = check(&chain, u64::MAX);
        for at in (0..240).chain(1020..1030) {
            for v in [0u8, 1, 0x7f, 0xff] {
                let mut f = good.clone();
                f[at] = v;
                let _ = check(&f, u64::MAX);
                let _ = check(&f, 7);
            }
        }
        let mut seed = 0x1234_5678_u64;
        for _ in 0..200 {
            let mut f = good.clone();
            for _ in 0..16 {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let at = (seed >> 33) as usize % 260;
                f[at] = (seed >> 13) as u8;
            }
            let _ = check(&f, u64::MAX);
        }
        let _ = check_dng(u64::MAX, &mut |_, _| Ok(vec![0xff; 16]));
        let _ = check_dng(u64::MAX, &mut |_, l| Ok(vec![b'I'; l.min(64) as usize]));
    }

    fn origin(from: &str, replaced_from: Option<&str>) -> ImportOrigin {
        ImportOrigin {
            from: from.into(),
            replaced_from: replaced_from.map(str::to_string),
            ..ImportOrigin::default()
        }
    }

    /// What `beforeImport` notes after converting to `dng`.
    fn made(dng: &str, kept: Option<&str>) -> Pending {
        Pending {
            dng: Some(dng.into()),
            done: Some("with the built-in converter".into()),
            kept: kept.map(str::to_string),
            ..Pending::default()
        }
    }

    #[test]
    fn import_outcomes() {
        let s = settings("cr2", "cr3");
        let none = Pending::default();
        let ours = made("IMG_1.dng", Some("/k/IMG_1.CR2"));
        // the host imported our DNG in the raw's place (its path may be spelled differently)
        assert_eq!(
            outcome(
                &s,
                &origin("C:\\t\\IMG_1.DNG", Some("/card/IMG_1.CR2")),
                &ours
            ),
            Outcome::Converted
        );
        // no note could be written: a DNG in the raw's place is taken as ours
        assert_eq!(
            outcome(&s, &origin("/t/IMG_1.dng", Some("/card/IMG_1.CR2")), &none),
            Outcome::Converted
        );
        // its DNG failed to import and the host imported the original instead
        let failed = ImportOrigin {
            replacement_failed: Some("/t/IMG_1.dng".into()),
            ..origin("/card/IMG_1.CR2", None)
        };
        assert!(matches!(
            outcome(&s, &failed, &ours),
            Outcome::NotConverted { why, log: true } if why.contains("failed to import")
        ));
        // the replacement was passed over
        assert!(matches!(
            outcome(&s, &origin("/card/IMG_1.CR2", None), &ours),
            Outcome::NotConverted { log: true, .. }
        ));
        // beforeImport's reason, already logged there
        let why = Pending {
            why: Some("the import adds files where they are".into()),
            ..Pending::default()
        };
        assert_eq!(
            outcome(&s, &origin("/card/IMG_1.CR3", None), &why),
            Outcome::NotConverted {
                why: "the import adds files where they are".into(),
                log: false
            }
        );
        assert!(matches!(
            outcome(&s, &origin("/card/IMG_1.CR3", None), &none),
            Outcome::NotConverted { log: false, .. }
        ));
        assert_eq!(
            outcome(&s, &origin("/card/IMG_1.JPG", None), &none),
            Outcome::Unlisted
        );
        // another plug-in's replacement is not ours to mark...
        assert_eq!(
            outcome(&s, &origin("/t/IMG_1.tif", Some("/card/IMG_1.CR2")), &none),
            Outcome::Unlisted
        );
        assert_eq!(
            outcome(&s, &origin("/t/IMG_1.dng", Some("/card/IMG_1.CR2")), &why),
            Outcome::Unlisted
        );
        assert_eq!(
            outcome(&s, &origin("/t/IMG_1.dng", Some("/card/IMG_1.NEF")), &ours),
            Outcome::Unlisted
        );
        // ...but when it replaced our DNG, ours was not converted
        assert!(matches!(
            outcome(&s, &origin("/t/other.dng", Some("/card/IMG_1.CR2")), &ours),
            Outcome::NotConverted { log: true, .. }
        ));
        assert_eq!(
            Pending::from_value(&json!({"dng": "a.dng", "done": "", "kept": 3})),
            Pending {
                dng: Some("a.dng".into()),
                ..Pending::default()
            }
        );
        assert_eq!(Pending::from_value(&Value::Null), Pending::default());
        assert_eq!(photo_id(&json!({"id": 7})), Some("7".into()));
        assert_eq!(photo_id(&json!({"id": "7"})), Some("7".into()));
        assert_eq!(photo_id(&json!({"id": null})), None);
        assert_eq!(photo_id(&json!({})), None);
        assert_eq!(unconverted_message(0), None);
        assert!(unconverted_message(2).unwrap().contains('2'));
    }

    #[test]
    fn job_and_after_import_off_wasm_never_panic() {
        // afterImport needs the settings: an error, never a panic
        assert!(
            handle(&Request(
                json!({"hook": "afterImport", "photos": [{"id": 1, "import": {"from": "/a.cr2"}}]})
            ))
            .is_err()
        );
        // the job handler writes what it can and goes on with the rest
        let fields: Vec<Value> = (0..FIELDS_PER_CALL + 3)
            .map(|i| json!([i.to_string(), "Converted from a.cr2"]))
            .collect();
        let r = handle(&Request(
            json!({"hook": "job", "state": {"fields": fields, "next": 0}}),
        ))
        .unwrap();
        assert_eq!(r["continue"]["next"], FIELDS_PER_CALL);
        let r = handle(&Request(
            json!({"hook": "job", "state": {"fields": fields, "next": FIELDS_PER_CALL}}),
        ))
        .unwrap();
        assert_eq!(r, json!({}));
        assert_eq!(
            handle(&Request(json!({"hook": "job", "state": 5}))).unwrap(),
            json!({})
        );
        assert_eq!(
            handle(&Request(
                json!({"hook": "job", "state": {"fields": [[1], "x", null], "next": "z"}})
            ))
            .unwrap(),
            json!({})
        );
    }

    #[test]
    fn requests_off_wasm_never_panic() {
        // off wasm every host call answers "no host": each request ends in a reply or an error
        let reply = before_import(&Request(
            json!({"hook": "beforeImport", "path": "/in/a.cr2", "mode": "copy", "tmpDir": "/t"}),
        ));
        assert_eq!(reply, json!({}));
        assert!(handle(&Request(json!({"hook": "nonsense"}))).is_err());
        assert!(handle(&Request(Value::Null)).is_err());
        assert!(handle(&Request(json!({"hook": "command", "command": "setup"}))).is_err());
    }
}
