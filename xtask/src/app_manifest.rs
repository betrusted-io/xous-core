// This module supports generating the app menus from the JSON manifest in the apps/ directory.
//
// Out-of-tree apps can contribute manifest fragments. A fragment is a JSON file with the
// same shape as `apps/manifest.json`; it is merged on top of the in-tree manifest at build
// time. Fragments are discovered from, in order of increasing precedence:
//
//   1. `<app>/manifest.json` for every app crate listed in the build (see
//      `xtask/src/app_manifest_fragments.md`)
//   2. `apps/fragments/*.json`, in filename order (a simple drop-in directory)
//
// Merging is deterministic: apps are emitted in sorted order, so an image built from the
// same set of fragments always produces byte-identical `apps.rs` and `app_autogen.rs`.
// Conflicting definitions of the same app name are a hard error rather than a silent
// last-writer-wins, because a wrong menu entry is very hard to debug on device.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::{
    fmt::Write as StdWrite,
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    string::String,
};

use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
struct AppManifest {
    context_name: String,
    menu_name: HashMap<String, HashMap<String, String>>,
    submenu: Option<u8>,
}

/// Where a manifest entry came from, for conflict reporting.
#[derive(Debug, Clone)]
struct Origin {
    path: PathBuf,
}
#[derive(Deserialize, Serialize, Debug)]
#[allow(dead_code)]
struct Locales {
    locales: HashMap<String, HashMap<String, String>>,
}

/// Load a single manifest (or fragment) from disk.
fn load_manifest(path: &Path) -> HashMap<String, AppManifest> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) => panic!("Failed to open manifest {}: {e}", path.display()),
    };
    let mut reader = std::io::BufReader::new(file);
    let mut content = String::new();
    reader.read_to_string(&mut content).expect("Failed to read the file");
    match serde_json::from_str(&content) {
        Ok(m) => m,
        Err(e) => panic!("Cannot parse manifest {}: {e}", path.display()),
    }
}

/// Discover out-of-tree manifest fragments.
///
/// Order matters: `apps/fragments/*.json` is applied *after* per-crate manifests, so a
/// downstream can override a vendored app without editing the app's own repo.
fn discover_fragments(apps: &[String]) -> Vec<PathBuf> { discover_fragments_in(Path::new("."), apps) }

/// Implementation of [`discover_fragments`] rooted at an explicit directory.
///
/// The returned paths are absolute so that later processing is independent of the
/// process working directory (the build chdirs around, and tests run concurrently).
fn discover_fragments_in(root: &Path, apps: &[String]) -> Vec<PathBuf> {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut fragments = Vec::<PathBuf>::new();

    // 1. Per-app-crate manifests. `apps` here are the crate names being built; for out-of-tree apps the crate
    //    directory is checked out under `apps/<name>/`.
    for app in apps {
        let candidate = root.join("apps").join(app).join("manifest.json");
        if candidate.exists() {
            fragments.push(candidate);
        }
    }

    // 2. Free-standing drop-in directory.
    let dir = root.join("apps/fragments");
    if let Ok(entries) = std::fs::read_dir(dir) {
        let mut extra: Vec<PathBuf> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().map(|x| x == "json").unwrap_or(false))
            .collect();
        // Sorted so builds are reproducible regardless of filesystem order.
        extra.sort();
        fragments.extend(extra);
    }

    fragments
}

/// Merge the in-tree manifest with any discovered fragments, relative to the process cwd.
fn load_merged_manifest(apps: &[String]) -> HashMap<String, AppManifest> {
    load_merged_manifest_in(Path::new("."), apps)
}

/// Implementation of [`load_merged_manifest`] rooted at an explicit directory.
fn load_merged_manifest_in(root: &Path, apps: &[String]) -> HashMap<String, AppManifest> {
    let base_path = root.join("apps/manifest.json");
    let base = load_manifest(&base_path);

    let mut merged = HashMap::<String, AppManifest>::new();
    let mut origins = HashMap::<String, Origin>::new();
    for (name, entry) in base.into_iter() {
        origins.insert(name.clone(), Origin { path: base_path.to_path_buf() });
        merged.insert(name, entry);
    }

    let mut seen_fragments = HashSet::<PathBuf>::new();
    for fragment in discover_fragments_in(root, apps) {
        if !seen_fragments.insert(fragment.clone()) {
            continue;
        }
        let entries = load_manifest(&fragment);
        for (name, entry) in entries.into_iter() {
            if let Some(existing) = merged.get(&name) {
                if existing == &entry {
                    // Identical duplicate: harmless (e.g. an app that also lives in-tree).
                    continue;
                }
                let previous = origins
                    .get(&name)
                    .map(|o| o.path.display().to_string())
                    .unwrap_or_else(|| "<unknown>".to_string());
                panic!(
                    "Conflicting app manifest entry `{name}`:\n  defined in {previous}\n  redefined in {}\n\nGive the app a unique key, or make the entries identical.",
                    fragment.display()
                );
            }
            origins.insert(name.clone(), Origin { path: fragment.clone() });
            merged.insert(name, entry);
        }
    }

    merged
}

pub(crate) fn generate_app_menus(apps: &[String]) {
    let manifest = load_merged_manifest(apps);

    // localization file
    // inject all the localization strings into the i18n file, which in theory reduces the churn on other
    // crates that depend on the global i18n file between build variants
    let mut l = BTreeMap::<String, BTreeMap<String, String>>::new();
    for (_app, manifest) in manifest.iter() {
        for (name, translations) in &manifest.menu_name {
            let mut map = BTreeMap::<String, String>::new();
            for (language, phrase) in translations {
                map.insert(language.to_string(), phrase.to_string());
            }
            l.insert(name.to_string(), map);
        }
    }
    // output a JSON localizations file, if things have changed
    let new_i18n = serde_json::to_string(&l).unwrap();
    overwrite_if_changed(&new_i18n, "apps/i18n.json");

    // output the Rust manifests - tailored just for the apps requested
    let mut working_set = BTreeMap::<String, &AppManifest>::new();
    // derive a working_set that is just the apps we requested
    for app in apps {
        if let Some(manifest) = manifest.get(app) {
            working_set.insert(app.to_string(), manifest);
        } else {
            // A menu-less app is legal (services, background apps), but a *typo* in the
            // app list silently produces an image with no menu entry. Warn so that is
            // visible without failing builds that intentionally omit an entry.
            println!("xtask: note: app `{app}` has no manifest entry; it will not appear in the app menu");
        }
    }

    // construct the gam_tokens
    let mut gam_tokens = String::new();
    writeln!(gam_tokens, "#![cfg_attr(rustfmt, rustfmt_skip)]").unwrap();
    writeln!(gam_tokens, "// This file is auto-generated by xtask/main.rs generate_app_menus()").unwrap();
    for (app_name, manifest) in working_set.iter() {
        writeln!(
            gam_tokens,
            "pub const APP_NAME_{}: &'static str = \"{}\";",
            app_name.to_uppercase().replace('-', "_"),
            manifest.context_name,
        )
        .unwrap();
        if let Some(menu_count) = manifest.submenu {
            for i in 0..menu_count {
                writeln!(
                    gam_tokens,
                    "pub const APP_MENU_{}_{}: &'static str = \"{} Submenu {}\";",
                    i,
                    app_name.to_uppercase().replace('-', "_"),
                    manifest.context_name,
                    i,
                )
                .unwrap();
            }
        }
    }
    writeln!(gam_tokens, "\npub const EXPECTED_APP_CONTEXTS: &[&'static str] = &[").unwrap();
    for (app_name, manifest) in working_set.iter() {
        writeln!(gam_tokens, "    APP_NAME_{},", app_name.to_uppercase().replace('-', "_"),).unwrap();
        if let Some(menu_count) = manifest.submenu {
            for i in 0..menu_count {
                writeln!(gam_tokens, "    APP_MENU_{}_{},", i, app_name.to_uppercase().replace('-', "_"),)
                    .unwrap();
            }
        }
    }
    writeln!(gam_tokens, "];").unwrap();
    overwrite_if_changed(&gam_tokens, "services/gam/src/apps.rs");

    // construct the app menu
    let mut menu = String::new();
    writeln!(menu, "#![cfg_attr(rustfmt, rustfmt_skip)]").unwrap();
    writeln!(menu, "// This file is auto-generated by xtask/main.rs generate_app_menus()").unwrap();
    if apps.is_empty() {
        writeln!(menu, "// NO APPS SELECTED: suppressing warning messages!").unwrap();
        writeln!(menu, "#![allow(dead_code)]").unwrap();
        writeln!(menu, "#![allow(unused_imports)]").unwrap();
        writeln!(menu, "#![allow(unused_variables)]").unwrap();
    }
    writeln!(
        menu,
        r####"use crate::StatusOpcode;
use gam::{{MenuItem, MenuPayload}};
use locales::t;
use num_traits::*;
use std::{{error::Error, fmt}};

#[derive(Debug)]
pub enum AppDispatchError {{
    IndexNotFound(usize),
}}

impl Error for AppDispatchError {{}}

impl fmt::Display for AppDispatchError {{
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {{
        match self {{
            AppDispatchError::IndexNotFound(app_index) => write!(f, "Index {{}} not found", app_index),
        }}
    }}
}}

pub(crate) fn app_dispatch(gam: &gam::Gam, token: [u32; 4], index: usize) -> Result<(), AppDispatchError> {{
    match index {{"####
    )
    .unwrap();
    for (index, (app_name, _manifest)) in working_set.iter().enumerate() {
        writeln!(
            menu,
            "        {} => {{
            gam.switch_to_app(gam::APP_NAME_{}, token).expect(\"couldn't raise app\");
            Ok(())
        }},",
            index,
            app_name.to_uppercase().replace('-', "_")
        )
        .unwrap();
    }
    writeln!(
        menu,
        r####"        _ => Err(AppDispatchError::IndexNotFound(index)),
    }}
}}

pub(crate) fn app_index_to_name(index: usize) -> Result<&'static str, AppDispatchError> {{
    match index {{"####
    )
    .unwrap();
    for (index, (_, _manifest)) in working_set.iter().enumerate() {
        for name in _manifest.menu_name.keys() {
            writeln!(menu, "        {} => Ok(t!(\"{}\", locales::LANG)),", index, name,).unwrap();
        }
    }
    writeln!(
        menu,
        r####"        _ => Err(AppDispatchError::IndexNotFound(index)),
    }}
}}

pub(crate) fn app_menu_items(menu_items: &mut Vec::<MenuItem>, status_conn: u32) {{
"####
    )
    .unwrap();
    for (index, (_app_name, manifest)) in working_set.iter().enumerate() {
        writeln!(menu, "    menu_items.push(MenuItem {{",).unwrap();
        assert_eq!(manifest.menu_name.len(), 1, "Improper menu name record entry");
        for name in manifest.menu_name.keys() {
            writeln!(menu, "        name: String::from(t!(\"{}\", locales::LANG)),", name).unwrap();
        }
        writeln!(menu, "        action_conn: Some(status_conn),",).unwrap();
        writeln!(menu, "        action_opcode: StatusOpcode::SwitchToApp.to_u32().unwrap(),",).unwrap();
        writeln!(menu, "        action_payload: MenuPayload::Scalar([{}, 0, 0, 0]),", index).unwrap();
        writeln!(menu, "        close_on_select: true,",).unwrap();
        writeln!(menu, "    }});\n",).unwrap();
    }
    writeln!(menu, "}}").unwrap();
    overwrite_if_changed(&menu, "services/status/src/app_autogen.rs");
    overwrite_if_changed(&menu, "services/cram-console/src/app_autogen.rs");
}

fn overwrite_if_changed(new_string: &String, old_file: &str) {
    let original = match OpenOptions::new().read(true).open(old_file) {
        Ok(mut ref_file) => {
            let mut buf = String::new();
            ref_file.read_to_string(&mut buf).expect("UTF-8 error in previous localization file");
            buf
        }
        _ => String::new(),
    };
    if &original != new_string {
        // println!("file change in i18n.json detected:");
        // println!("Old: {}", original);
        // println!("New: {}", new_string);
        let mut new_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(old_file)
            .expect("Can't open our gam manifest for writing");
        write!(new_file, "{}", new_string).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    /// Serializes tests that must change the process working directory.
    static CWD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Create a throwaway tree with an `apps/` dir, then run `f` rooted there.
    ///
    /// No `chdir`: the loaders take an explicit root, so tests are safe to run
    /// concurrently (cargo runs them in threads within one process).
    fn in_temp_root<F: FnOnce(&Path)>(base_manifest: &str, f: F) {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path();
        fs::create_dir_all(root.join("apps")).unwrap();
        fs::write(root.join("apps/manifest.json"), base_manifest).unwrap();
        f(root);
    }

    const BASE: &str = r#"{
        "hello": {
            "context_name": "hello world",
            "menu_name": { "appmenu.hello": { "en": "Hello", "fr": "Bonjour", "ja": "こんにちは", "zh": "你好" } }
        }
    }"#;

    fn fragment_json(name: &str, context: &str) -> String {
        format!(
            r#"{{ "{}": {{ "context_name": "{}", "menu_name": {{ "appmenu.{}": {{ "en": "{}", "fr": "{}", "ja": "{}", "zh": "{}" }} }} }} }}"#,
            name, context, name, context, context, context, context
        )
    }

    #[test]
    fn merges_drop_in_fragment() {
        in_temp_root(BASE, |root| {
            fs::create_dir_all(root.join("apps/fragments")).unwrap();
            fs::write(root.join("apps/fragments/edlin.json"), fragment_json("edlin", "edlin")).unwrap();

            let merged = load_merged_manifest_in(root, &[]);
            assert!(merged.contains_key("hello"), "in-tree entry preserved");
            assert!(merged.contains_key("edlin"), "fragment merged in");
            assert_eq!(merged["edlin"].context_name, "edlin");
        });
    }

    #[test]
    fn merges_per_app_crate_manifest() {
        in_temp_root(BASE, |root| {
            fs::create_dir_all(root.join("apps/amber")).unwrap();
            fs::write(root.join("apps/amber/manifest.json"), fragment_json("amber", "amber app")).unwrap();

            // Only discovered when the app is actually in the build list.
            let empty = load_merged_manifest_in(root, &[]);
            assert!(!empty.contains_key("amber"), "not merged unless selected");

            let selected = load_merged_manifest_in(root, &["amber".to_string()]);
            assert!(selected.contains_key("amber"), "merged when selected");
            assert_eq!(selected["amber"].context_name, "amber app");
        });
    }

    #[test]
    fn identical_duplicate_is_allowed() {
        in_temp_root(BASE, |root| {
            fs::create_dir_all(root.join("apps/fragments")).unwrap();
            // Same shape as the in-tree `hello` entry, with every field matching.
            fs::write(
                root.join("apps/fragments/hello.json"),
                r#"{ "hello": { "context_name": "hello world", "menu_name": { "appmenu.hello": { "en": "Hello", "fr": "Bonjour", "ja": "こんにちは", "zh": "你好" } } } }"#,
            )
            .unwrap();
            let merged = load_merged_manifest_in(root, &[]);
            assert_eq!(merged.len(), 1);
        });
    }

    #[test]
    #[should_panic(expected = "Conflicting app manifest entry")]
    fn conflicting_duplicate_is_fatal() {
        in_temp_root(BASE, |root| {
            fs::create_dir_all(root.join("apps/fragments")).unwrap();
            fs::write(root.join("apps/fragments/hello.json"), fragment_json("hello", "different")).unwrap();
            let _ = load_merged_manifest_in(root, &[]);
        });
    }

    #[test]
    fn fragments_are_ordered_deterministically() {
        in_temp_root(BASE, |root| {
            fs::create_dir_all(root.join("apps/fragments")).unwrap();
            for name in ["zzz", "aaa", "mmm"] {
                fs::write(root.join(format!("apps/fragments/{name}.json")), fragment_json(name, name))
                    .unwrap();
            }
            let found = discover_fragments_in(root, &[]);
            let names: Vec<String> =
                found.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
            assert_eq!(names, vec!["aaa.json", "mmm.json", "zzz.json"]);
        });
    }

    #[test]
    fn non_json_files_in_fragments_dir_ignored() {
        in_temp_root(BASE, |root| {
            fs::create_dir_all(root.join("apps/fragments")).unwrap();
            fs::write(root.join("apps/fragments/README.md"), "not a manifest").unwrap();
            fs::write(root.join("apps/fragments/ok.json"), fragment_json("ok", "ok")).unwrap();
            let found = discover_fragments_in(root, &[]);
            assert_eq!(found.len(), 1);
            assert!(found[0].ends_with("ok.json"));
        });
    }

    /// End-to-end check that a fragment for a *selected* app reaches the generated
    /// Rust sources, which is what actually makes an app appear in the menu.
    ///
    /// `generate_app_menus` writes to hard-coded relative paths, so this test must
    /// chdir. It therefore takes a global lock to avoid racing other tests that
    /// run concurrently in the same process.
    #[test]
    fn fragment_reaches_generated_sources() {
        let _guard = CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path();
        for dir in ["apps/fragments", "services/gam/src", "services/status/src", "services/cram-console/src"]
        {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("apps/manifest.json"), BASE).unwrap();
        fs::write(root.join("apps/fragments/edlin.json"), fragment_json("edlin", "edlin")).unwrap();

        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(root).unwrap();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            generate_app_menus(&["hello".to_string(), "edlin".to_string()]);
        }));
        std::env::set_current_dir(previous).unwrap();
        if let Err(e) = result {
            std::panic::resume_unwind(e);
        }

        let apps_rs = fs::read_to_string(root.join("services/gam/src/apps.rs")).unwrap();
        assert!(apps_rs.contains("APP_NAME_EDLIN"), "fragment's app missing from apps.rs");
        assert!(apps_rs.contains("APP_NAME_HELLO"), "in-tree app missing from apps.rs");

        let autogen = fs::read_to_string(root.join("services/status/src/app_autogen.rs")).unwrap();
        assert!(autogen.contains("appmenu.edlin"), "fragment's menu label missing from autogen");

        let i18n = fs::read_to_string(root.join("apps/i18n.json")).unwrap();
        assert!(i18n.contains("appmenu.edlin"));
        assert!(i18n.contains("appmenu.hello"));
    }

    /// A selected app with no manifest entry must not appear, but must not be fatal.
    #[test]
    fn unlisted_app_is_skipped_not_fatal() {
        let _guard = CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path();
        for dir in ["services/gam/src", "services/status/src", "services/cram-console/src"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::create_dir_all(root.join("apps")).unwrap();
        fs::write(root.join("apps/manifest.json"), BASE).unwrap();

        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(root).unwrap();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            generate_app_menus(&["hello".to_string(), "typo-app".to_string()]);
        }));
        std::env::set_current_dir(previous).unwrap();
        if let Err(e) = result {
            std::panic::resume_unwind(e);
        }

        let apps_rs = fs::read_to_string(root.join("services/gam/src/apps.rs")).unwrap();
        assert!(apps_rs.contains("APP_NAME_HELLO"));
        assert!(!apps_rs.contains("TYPO_APP"));
    }
}
