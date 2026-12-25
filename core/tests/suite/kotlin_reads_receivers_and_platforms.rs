//! Kotlin calls the way kotlin-result, colormath, klaxon and KotlinPoet
//! write them — each case a call muundo missed, or misplaced, against the
//! compiled classes.
//!
//! A bare call in an extension function on a foreign type reaches no
//! extension declared on a type of the tree. An `expect` class constructed is
//! its `actual`. A smart cast narrows a name in its branch, and a member of
//! the narrowed type comes before an extension. An extension is told among
//! its overloads by its receiver's type: written, converted, or returned by
//! another extension. A property of another object named like a type is that
//! property. An interface is never the overload called. An elvis
//! construction types its name.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tree of files, analysed: `(file, line, callee, resolution, declaration
/// line)` per edge.
fn answers(files: &[(&str, &str)]) -> Vec<(String, u32, String, String, Option<u32>)> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-kotlin-receivers-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    for (path, body) in files {
        let at = Path::new(&dir).join(path);
        std::fs::create_dir_all(at.parent().expect("a parent")).expect("dir");
        std::fs::write(at, body).expect("write");
    }
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir,
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
    .call_edges
    .iter()
    .map(|e| {
        (
            e.file_path.clone(),
            e.line_number,
            e.callee.clone(),
            format!("{:?}", e.resolution),
            e.declaration_line,
        )
    })
    .collect()
}

/// The answers on one line of one file, with the declaration line.
fn on(found: &[(String, u32, String, String, Option<u32>)], file: &str, line: u32) -> Vec<String> {
    let mut named: Vec<String> = found
        .iter()
        .filter(|(f, l, _, _, _)| f == file && *l == line)
        .map(|(_, _, c, r, d)| format!("{c} [{r}] @{d:?}"))
        .collect();
    named.sort();
    named
}

/// `iterator()` in `fun Iterable<T>.tryReduce()` is the `Iterable`'s, not
/// `Result.iterator()`; `throw BindingException()` constructs the `actual`.
#[test]
fn an_implicit_receiver_and_an_actual_are_what_runs() {
    let found = answers(&[
        (
            "src/commonMain/kotlin/p/ResultIterator.kt",
            "package p\n\nclass Result<V>\n\npublic fun <V> Result<V>.iterator(): Iterator<V> = TODO()\n",
        ),
        (
            "src/commonMain/kotlin/p/Try.kt",
            "package p\n\npublic fun <T> Iterable<T>.tryReduce(): T? {\n    val iterator = iterator()\n    return null\n}\n",
        ),
        (
            "src/commonMain/kotlin/p/Binding.kt",
            "package p\n\npublic expect class BindingException() : Exception\n\nfun fail(): Nothing {\n    throw BindingException()\n}\n",
        ),
        (
            "src/jvmMain/kotlin/p/BindingException.kt",
            "package p\n\npublic actual class BindingException : Exception()\n",
        ),
    ]);
    let line = on(&found, "src/commonMain/kotlin/p/Try.kt", 4);
    assert!(line.iter().all(|a| !a.contains("InTree")), "{line:?}");
    let line = on(&found, "src/commonMain/kotlin/p/Binding.kt", 6);
    assert!(
        line.iter()
            .any(|a| a.starts_with("src/jvmMain/kotlin/p/BindingException.kt::BindingException")),
        "{line:?}"
    );
}

/// `is RGB -> color.convertTo(1)` runs `RGB.convertTo`, the member, though
/// an extension `Color.convertTo` is declared; `x.spow(g)` with `x: Float`
/// is `Float.spow`, and `x.toDouble().spow(g)` is `Double.spow`.
#[test]
fn a_smart_cast_and_a_receivers_type_pick_the_declaration() {
    let found = answers(&[(
        "p/C.kt",
        "package p\n\ninterface Color\nclass RGB : Color { fun convertTo(space: Int): Color = this }\nfun Color.convertTo(space: Int): Color = this\n\nfun f(color: Color): Color = when (color) {\n    is RGB -> color.convertTo(1)\n    else -> color\n}\n\ninternal fun Double.spow(p: Double): Double = this\ninternal fun Float.spow(p: Double): Double = toDouble().spow(p)\n\nfun g(x: Float, gamma: Double): Double {\n    x.spow(gamma)\n    return x.toDouble().spow(gamma)\n}\n",
    )]);
    assert_eq!(
        on(&found, "p/C.kt", 8),
        vec!["p/C.kt::RGB::convertTo [Some(InTree)] @None".to_string()]
    );
    assert_eq!(
        on(&found, "p/C.kt", 16),
        vec!["p/C.kt::spow [Some(InTree)] @Some(13)".to_string()]
    );
    assert!(
        on(&found, "p/C.kt", 17).contains(&"p/C.kt::spow [Some(InTree)] @Some(12)".to_string()),
        "{:?}",
        on(&found, "p/C.kt", 17)
    );
}

/// `XYZColorSpace(wp)` beside `interface XYZColorSpace` is the factory;
/// `val lexer = passed ?: Lexer()` holds a `Lexer`.
#[test]
fn an_interface_is_never_called_and_an_elvis_types_its_name() {
    let found = answers(&[(
        "p/X.kt",
        "package p\n\ninterface XYZColorSpace\nfun XYZColorSpace(whitePoint: Int): XYZColorSpace = TODO()\n\nclass Lexer { fun nextToken(): Int = 0 }\n\nfun use(passed: Lexer?) {\n    XYZColorSpace(1)\n    val lexer = passed ?: Lexer()\n    lexer.nextToken()\n}\n",
    )]);
    assert_eq!(
        on(&found, "p/X.kt", 9),
        vec!["p/X.kt::XYZColorSpace [Some(InTree)] @Some(4)".to_string()]
    );
    assert!(
        on(&found, "p/X.kt", 11)
            .contains(&"p/X.kt::Lexer::nextToken [Some(InTree)] @None".to_string()),
        "{:?}",
        on(&found, "p/X.kt", 11)
    );
}
