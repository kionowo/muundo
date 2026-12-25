//! The names a language itself answers for: Python's `len`, Rust's `Some`,
//! Go's `append`, a test runner's `describe`.
//!
//! A bare call to one of these, where the tree declares no such name, reaches
//! the language and not the tree. The lists are what makes that proof rather
//! than a guess, so each is closed and says where it comes from: they live as
//! data in `core/data/builtins/`, one file per language with its source and
//! version at the head, and are compiled into the binary. A report therefore
//! answers by the lists of the build that produced it, and replays the same.
//!
//! A name missing from a list leaves its calls open, as they were. Keeping a
//! list current with its language only ever adds names.

use std::sync::LazyLock;

use crate::parser::Language;

/// The names of one list file: one per line, `#` lines and blank ones skipped.
fn names(text: &'static str) -> Vec<&'static str> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect()
}

/// One list, read from its file the first time it is asked for.
macro_rules! list {
    ($file:literal) => {
        LazyLock::new(|| names(include_str!(concat!("../data/builtins/", $file))))
    };
}

static PYTHON: LazyLock<Vec<&str>> = list!("python.txt");
static PYTHON_EXCEPTIONS: LazyLock<Vec<&str>> = list!("python-exceptions.txt");
static RUST: LazyLock<Vec<&str>> = list!("rust.txt");
static GO: LazyLock<Vec<&str>> = list!("go.txt");
static KOTLIN: LazyLock<Vec<&str>> = list!("kotlin.txt");
static TEST_RUNNERS: LazyLock<Vec<&str>> = list!("test-runners.txt");
static ARKUI: LazyLock<Vec<&str>> = list!("arkui.txt");
static CSHARP: LazyLock<Vec<&str>> = list!("csharp.txt");

/// The names `lang` answers for in `file`: its own list, and a second one it
/// adds — Python's exception classes, ArkTS's test runners.
pub(crate) fn the_names_a_language_answers_for(
    lang: Language,
    file: &str,
) -> Option<(&'static [&'static str], &'static [&'static str])> {
    use Language::*;
    Some(match lang {
        Python => (&PYTHON, &PYTHON_EXCEPTIONS),
        Rust => (&RUST, &[]),
        Go => (&GO, &[]),
        // A Gradle script's lambdas run with the project as `this`, whose
        // members a bare name reaches first.
        Kotlin if !file.ends_with(".kts") => (&KOTLIN, &[]),
        ArkTs => (&ARKUI, &TEST_RUNNERS),
        JavaScript | TypeScript | Tsx => (&TEST_RUNNERS, &[]),
        CSharp => (&CSHARP, &[]),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_list_is_names_one_per_line_and_none_twice() {
        for list in [
            &PYTHON,
            &PYTHON_EXCEPTIONS,
            &RUST,
            &GO,
            &KOTLIN,
            &TEST_RUNNERS,
            &ARKUI,
            &CSHARP,
        ] {
            assert!(!list.is_empty());
            let mut seen = std::collections::HashSet::new();
            for name in list.iter() {
                assert!(
                    name.chars()
                        .all(|c| c.is_alphanumeric() || c == '_' || c == '$'),
                    "{name:?} is not a name"
                );
                assert!(seen.insert(*name), "{name} is listed twice");
            }
        }
    }

    #[test]
    fn a_gradle_script_answers_by_no_kotlin_list() {
        assert!(the_names_a_language_answers_for(Language::Kotlin, "a/b.kt").is_some());
        assert!(the_names_a_language_answers_for(Language::Kotlin, "build.gradle.kts").is_none());
        let (go, _) = the_names_a_language_answers_for(Language::Go, "main.go").unwrap();
        assert!(go.contains(&"append"));
    }
}
