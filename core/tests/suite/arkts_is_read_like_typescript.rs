//! ArkTS — HarmonyOS's language — must come out shaped exactly like TypeScript.
//!
//! It is TypeScript plus nine node kinds: the grammar declares the same 177
//! named kinds and removes none. So the TypeScript extractor reads it, and only
//! the extras need naming. One of them carries all the meaning:
//! `struct_declaration`, ArkUI's component, which is what a HarmonyOS screen
//! is.
//!
//! Two things this pins, because each fails silently:
//!
//! * a `struct` must be reported as a **class**. Otherwise an ArkTS screen has
//!   no entity at all, and a file of 200 lines analyses to nothing;
//! * a `struct`'s methods must be **qualified by it**. Otherwise every
//!   component in a file named its methods `Page.ets::build`, and two screens
//!   with a `build()` — which is all of them — collapsed onto one entity. That
//!   is what happened before `struct_declaration` reached the scope chain, and
//!   nothing failed: the count was simply lower.

use muundo_core::parser::{parse_file, Language};

/// One file with two components, which is what catches a collapsed scope.
const TWO_SCREENS: &str = r#"
import { AppInfo } from '../app/AppInfo';

@Entry
@ComponentV2
struct About {
  @Local private versionName: string = '';

  aboutToAppear(): void {
    AppInfo.getVersionName().then((v: string) => { this.versionName = v; });
  }

  build() {
    Column() {
      Text(this.versionName).fontSize(18);
    }
  }
}

@Component
struct Settings {
  build() {
    Column() { Text('settings'); }
  }
}
"#;

/// The same shape in plain TypeScript, to compare against rather than to
/// assert absolute strings: what matters is that the two agree.
const TWO_CLASSES: &str = r#"
import { AppInfo } from '../app/AppInfo';

class About {
  private versionName: string = '';
  aboutToAppear(): void {
    AppInfo.getVersionName().then((v: string) => { this.versionName = v; });
  }
  build() {}
}

class Settings {
  build() {}
}
"#;

/// Write `source` under `name` in a fresh directory and parse it.
///
/// The public entry point takes a path, and it is the path that selects the
/// grammar — which is half of what these tests are about.
fn parse(source: &str, name: &str) -> muundo_core::parser::ParsedFile {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-arkts-{}-{}-{}",
        std::process::id(),
        name.replace('/', "_"),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join(name);
    std::fs::write(&path, source).expect("write");
    parse_file(&path).expect("the file parses")
}

/// `(kind, qualified name)` for every entity, sorted, with the temp directory
/// stripped back to the bare file name.
fn names(source: &str, name: &str) -> Vec<(String, String)> {
    let parsed = parse(source, name);
    let mut out: Vec<(String, String)> = parsed
        .entities
        .iter()
        .map(|e| {
            let q = e.qualified_name.clone();
            let short = match q.rsplit_once('/') {
                Some((_, tail)) => tail.to_string(),
                None => q,
            };
            (format!("{:?}", e.entity_type), short)
        })
        .collect();
    out.sort();
    out
}

#[test]
fn an_ets_file_selects_the_arkts_grammar() {
    assert_eq!(Language::from_extension("ets"), Some(Language::ArkTs));
    assert!(Language::ArkTs.is_typescript_family());
}

#[test]
fn a_component_is_an_entity_and_its_methods_belong_to_it() {
    let found = names(TWO_SCREENS, "Screens.ets");
    let qualified: Vec<&str> = found.iter().map(|(_, q)| q.as_str()).collect();

    // The components themselves.
    assert!(
        qualified.contains(&"Screens.ets::About"),
        "the About component has no entity: {found:?}"
    );
    assert!(
        qualified.contains(&"Screens.ets::Settings"),
        "the Settings component has no entity: {found:?}"
    );

    // And the method of each, under its own component. Both are called
    // `build`, which is the case that used to produce one entity for two.
    assert!(
        qualified.contains(&"Screens.ets::About::build"),
        "About::build is not qualified by its struct: {found:?}"
    );
    assert!(
        qualified.contains(&"Screens.ets::Settings::build"),
        "Settings::build is not qualified by its struct: {found:?}"
    );
}

#[test]
fn arkts_and_typescript_agree_on_the_same_shape() {
    let arkts = names(TWO_SCREENS, "x.ets");
    let typescript = names(TWO_CLASSES, "x.ts");

    // Drop the file name, keep the entity path: the two files differ in name
    // by construction.
    let strip = |v: Vec<(String, String)>| -> Vec<(String, String)> {
        v.into_iter()
            .map(|(t, q)| {
                (
                    t,
                    q.split_once("::").map(|(_, r)| r.to_string()).unwrap_or(q),
                )
            })
            .collect()
    };

    assert_eq!(
        strip(arkts),
        strip(typescript),
        "an ArkTS component and the equivalent TypeScript class must yield the \
         same entities under the same names — they are read by the same extractor"
    );
}

#[test]
fn the_arkui_declarative_body_does_not_break_the_parse() {
    // `Column() { … }` with a trailing block is NOT valid TypeScript, and the
    // TypeScript grammar recovers from it with syntax errors — reading nothing
    // under the damaged region. That is why this needs its own grammar and not
    // a rename of `.ets` to `.ts`.
    let parsed = parse(TWO_SCREENS, "Clean.ets");
    assert!(
        parsed.parse_recovery.is_none(),
        "the ArkUI body produced syntax errors — the grammar is not the ArkTS \
         one: {:?}",
        parsed.parse_recovery,
    );
    assert_eq!(parsed.language, Language::ArkTs);
}

/// An `.ets` file that imports a sibling `.ets` file, and calls what it got.
///
/// Two separate things had to be wrong at once for this to fail, and both
/// were: the resolver dispatched on `TypeScript | Tsx | JavaScript` written
/// out by hand, so ArkTS fell through to the generic basename path; and the
/// list of extensions a relative specifier may end in had no `ets` in it. A
/// HarmonyOS application is `.ets` importing `.ets` almost everywhere, so
/// every cross-file call in one came out `unresolved`.
#[test]
fn an_ets_file_reaches_a_sibling_ets_module() {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-arkts-import-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    std::fs::write(
        dir.join("Helper.ets"),
        "export function formatSize(n: number): string { return `${n}`; }\n",
    )
    .expect("write");
    std::fs::write(
        dir.join("Page.ets"),
        "import { formatSize } from './Helper';\n\n\
         @Component\n\
         struct Page {\n\
         \x20 build() { Text(formatSize(3)); }\n\
         }\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let edge = report
        .call_edges
        .iter()
        .find(|e| e.callee.ends_with("formatSize"))
        .unwrap_or_else(|| panic!("no call to formatSize: {:?}", report.call_edges));
    assert!(
        edge.callee.contains("Helper.ets"),
        "the call did not reach the sibling module: {}",
        edge.callee
    );
    let _ = std::fs::remove_dir_all(&dir);
}
