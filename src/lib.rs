//! Convert on Import: a Chromaforge plug-in that converts raw files to DNG while an import
//! prepares them.
//!
//! - **Settings** map extensions to a converter: those listed under *built-in* go through the
//!   app's own DNG converter (`convert.toDng`), those listed under *external* through the
//!   installed converter chosen in *External converter* (DNGLab or Adobe DNG Converter, declared
//!   with `"hooks": true` so they may run during imports, `program.run`). *Keep a copy of each
//!   original* copies the raw into a folder the user chooses before the DNG replaces it.
//! - **`beforeImport`**: a listed file in an import that copies or moves is converted into the
//!   import's scratch folder (`tmpDir`) and the reply `{"replace": dng, "temporary": true}` imports
//!   the DNG instead; the host deletes it once the library has its copy. Anything else, and every
//!   failure, imports the original as it is: the reason goes to the plug-in's log.
//! - **Show Converter Setup…** (menu command): says which extensions go where and whether the
//!   external converter is installed and allowed.
//!
//! Every call runs in a fresh instance, so nothing is kept between calls. No code path panics:
//! malformed settings or requests fall back to "import the original".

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
use lcc_plugin_sdk::{Request, export_plugin, host, replace_with};

/// The manifest; `version`, `description`, `author`, `homepage`, `repository` and `license` come
/// from `Cargo.toml` (`export_plugin!(package: …)`).
const MANIFEST: &str = r#"{
  "id": "io.github.emmertex.convert-on-import",
  "name": "Convert on Import",
  "requires": ["about", "settings", "programs", "programRun", "beforeImport", "importFiles",
               "convert", "fsFiles", "folderSettings"],
  "permissions": {
    "programs": [
      {"id": "dnglab", "name": "DNGLab", "windowsExe": "dnglab.exe", "linuxExe": "dnglab", "hooks": true},
      {"id": "adobe-dng-converter", "name": "Adobe DNG Converter", "macBundleIds": ["com.adobe.DNGConverter"],
       "windowsExe": "Adobe DNG Converter.exe", "hooks": true}
    ]
  },
  "settings": [
    {"key": "builtinExtensions", "label": "Convert with the built-in DNG converter (extensions, comma-separated, e.g. cr2, nef)", "type": "text", "default": ""},
    {"key": "externalExtensions", "label": "Convert with the external converter (extensions, comma-separated)", "type": "text", "default": ""},
    {"key": "externalConverter", "label": "External converter", "type": "choice", "options": ["DNGLab", "Adobe DNG Converter"], "default": "DNGLab"},
    {"key": "keepOriginal", "label": "Keep a copy of each original raw that is converted", "type": "bool", "default": false},
    {"key": "originalsFolder", "label": "Folder for the kept originals", "type": "folder", "write": true}
  ],
  "hooks": {"beforeImport": true},
  "commands": [{"id": "setup", "label": "Show Converter Setup…"}]
}"#;

/// The file name an external converter writes in its run folder.
const PROGRAM_OUT: &str = "out.dng";
/// How many numbered names (`IMG_1-2.dng`, …) are tried before giving up.
const MAX_NAME_TRIES: u32 = 1000;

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
    keep_original: bool,
    /// The chosen folder for kept originals; empty while none is chosen.
    originals: String,
}

impl Settings {
    fn from_value(v: &Value) -> Self {
        let text = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("");
        Settings {
            builtin: parse_extensions(text("builtinExtensions")),
            external: parse_extensions(text("externalExtensions")),
            program: Program::from_setting(text("externalConverter")),
            keep_original: v
                .get("keepOriginal")
                .and_then(Value::as_bool)
                .unwrap_or(false),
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

/// What to do with one file.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Plan {
    /// Import it as it is; `Some(why)` is logged (a listed file that can't be converted here).
    Keep(Option<String>),
    /// Convert it, and copy the original into `keep_in` first when set.
    Convert {
        converter: Converter,
        keep_in: Option<String>,
    },
}

/// Decides what happens to `path` in an import of `mode` with scratch folder `tmp_dir`.
fn plan(settings: &Settings, path: &str, mode: &str, tmp_dir: &str) -> Plan {
    let (_, ext) = split_name(file_name(path));
    let Some(converter) = settings.converter_for(&ext.to_ascii_lowercase()) else {
        return Plan::Keep(None);
    };
    if mode != "copy" && mode != "move" {
        return Plan::Keep(Some(
            "kept: an import that adds files where they are can't take a converted copy".into(),
        ));
    }
    if tmp_dir.trim().is_empty() {
        return Plan::Keep(Some(
            "kept: the app gave this import no scratch folder".into(),
        ));
    }
    let keep_in = if settings.keep_original {
        if settings.originals.is_empty() {
            return Plan::Keep(Some(
                "kept: \"Keep a copy of each original\" is on but no folder is chosen for the originals".into(),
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
        "command" if req.command() == "setup" => setup(),
        other => Err(format!("unsupported request {other}")),
    }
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
    match plan(&settings, path, req.import_mode(), req.tmp_dir()) {
        Plan::Keep(None) => json!({}),
        Plan::Keep(Some(why)) => {
            host::log(&format!("{path}: {why}"));
            json!({})
        }
        Plan::Convert { converter, keep_in } => {
            match convert(path, req.tmp_dir(), converter, keep_in.as_deref()) {
                Ok(reply) => reply,
                Err(e) => {
                    host::log(&format!(
                        "{path}: not converted, the original imports ({e})"
                    ));
                    json!({})
                }
            }
        }
    }
}

/// Converts `path` into `tmp`, keeps the original in `keep_in` when asked, and answers with the
/// temporary replacement.
fn convert(
    path: &str,
    tmp: &str,
    converter: Converter,
    keep_in: Option<&str>,
) -> Result<Value, String> {
    let (stem, _) = split_name(file_name(path));
    let out = first_free(tmp, stem, "dng", &mut |p| Ok(host::stat(p)?.is_some()))?;
    match converter {
        Converter::BuiltIn => {
            host::convert_to_dng(path, &out)?;
        }
        Converter::External(program) => run_program(program, path, &out)?,
    }
    let kept = match keep_in {
        Some(folder) => match keep_original(path, folder) {
            Ok(dest) => Some(dest),
            Err(e) => {
                // the scratch folder goes with the import anyway; tidy now
                let _ = host::remove(&out);
                return Err(format!("the original could not be kept ({e})"));
            }
        },
        None => None,
    };
    let by = match converter {
        Converter::BuiltIn => "the built-in converter".to_string(),
        Converter::External(p) => p.name().to_string(),
    };
    match kept {
        Some(k) => host::log(&format!(
            "{path}: converted with {by}; original kept as {k}"
        )),
        None => host::log(&format!("{path}: converted with {by}")),
    }
    Ok(replace_with(&out, true))
}

/// Runs `program` on `path` to its end and copies the DNG it made to `out`.
fn run_program(program: Program, path: &str, out: &str) -> Result<(), String> {
    let args = program.args(path);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let ran = host::program_run(program.id(), &refs, json!({}), None)?;
    if let Some(code) = ran.get("code").and_then(Value::as_i64).filter(|c| *c != 0) {
        return Err(format!("{} exited with {code}", program.name()));
    }
    let dir = ran
        .get("tmpDir")
        .and_then(Value::as_str)
        .filter(|d| !d.is_empty())
        .ok_or("the converter's run folder is unknown")?;
    let made = join(dir, PROGRAM_OUT);
    match host::stat(&made)? {
        Some(s) if !s.dir && s.size > 0 => {}
        _ => return Err(format!("{} made no DNG", program.name())),
    }
    // the run's folder is deleted when this call ends: copy the DNG out now (verified)
    host::copy(&made, out, None, false).map(|_| ())
}

/// Copies the original at `path` into `folder` under a free name; → where it went.
fn keep_original(path: &str, folder: &str) -> Result<String, String> {
    let (stem, ext) = split_name(file_name(path));
    let dest = first_free(folder, stem, ext, &mut |p| Ok(host::stat(p)?.is_some()))?;
    host::copy(path, &dest, None, false)?;
    Ok(dest)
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
            Some(ProgramState { installed: false, .. }) => {
                format!("{} is not installed: those files import unconverted.", s.program.name())
            }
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
            "importFiles",
            "convert",
            "fsFiles",
            "folderSettings",
        ] {
            assert!(requires.contains(&f), "{f}");
        }
        assert_eq!(m["license"], "GPL-3.0-or-later");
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
        assert!(s.builtin.is_empty() && !s.keep_original);
        assert_eq!(s.program, Program::Adobe);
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
        assert_eq!(plan(&s, "/in/a.jpg", "copy", "/tmp"), Plan::Keep(None));
        assert_eq!(plan(&s, "/in/noext", "copy", "/tmp"), Plan::Keep(None));
        assert_eq!(
            plan(&s, "/in/a.CR2", "copy", "/tmp"),
            Plan::Convert {
                converter: Converter::BuiltIn,
                keep_in: None
            }
        );
        assert_eq!(
            plan(&s, "/in/a.cr3", "move", "/tmp"),
            Plan::Convert {
                converter: Converter::External(Program::DngLab),
                keep_in: None
            }
        );
        assert!(matches!(
            plan(&s, "/in/a.cr2", "add", "/tmp"),
            Plan::Keep(Some(_))
        ));
        assert!(matches!(
            plan(&s, "/in/a.cr2", "", "/tmp"),
            Plan::Keep(Some(_))
        ));
        assert!(matches!(
            plan(&s, "/in/a.cr2", "copy", " "),
            Plan::Keep(Some(_))
        ));

        let mut keep = s.clone();
        keep.keep_original = true;
        assert!(
            matches!(
                plan(&keep, "/in/a.cr2", "copy", "/tmp"),
                Plan::Keep(Some(_))
            ),
            "no folder chosen"
        );
        assert_eq!(
            plan(&keep, "/in/a.jpg", "copy", "/tmp"),
            Plan::Keep(None),
            "unlisted files stay silent"
        );
        keep.originals = "/arch".into();
        assert_eq!(
            plan(&keep, "/in/a.cr2", "copy", "/tmp"),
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
