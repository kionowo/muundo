//! What KotlinPoet and klaxon taught the Kotlin reader, each a missed or a
//! false edge until it was written down.
//!
//! A class's fields hold the type written for them or constructed into them.
//! A `vararg` and a default value are the parameter's, not parameters of
//! their own. An extension function is reached through its receiver's type,
//! by line when two share a file, and never from a foreign type named as
//! such. The `Builder` a factory returns is the one nested beside it. A
//! trailing lambda is an argument. A spread reaches only a variadic. A
//! type's own member outranks a nested class's. `!f()` calls `f`.

use muundo_core::models::CallResolution;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-kotlin-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// The report of a tree written under `src/<set>/…` paths.
fn analyzed(files: &[(&str, &str)]) -> (PathBuf, muundo_core::models::AnalysisReport) {
    let dir = scratch();
    for (path, text) in files {
        let at = dir.join(path);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(at, text).unwrap();
    }
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    (dir, report)
}

/// The one edge at a line whose callee ends with the leaf: `(callee,
/// resolution, declaration line)`.
fn edge(
    report: &muundo_core::models::AnalysisReport,
    file: &str,
    line: u32,
    leaf: &str,
) -> Option<(String, Option<CallResolution>, Option<u32>)> {
    report
        .call_edges
        .iter()
        .filter(|e| e.file_path == file && e.line_number == line)
        .find(|e| e.callee.ends_with(leaf))
        .map(|e| (e.callee.clone(), e.resolution, e.declaration_line))
}

const UTIL_COMMON: &str = "package p\n\
internal expect fun <T> Collection<T>.toImmutableList(): List<T>\n\
internal expect fun Char.isJavaIdentifierStart(): Boolean\n";

const UTIL_JVM: &str = "package p\n\
\n\
internal actual fun <T> Collection<T>.toImmutableList(): List<T> = this\n\
internal actual fun Char.isJavaIdentifierStart(): Boolean = true\n\
internal actual fun CodePoint.isJavaIdentifierStart(): Boolean = true\n\
internal actual fun CodePoint.isLowerCase(): Boolean = Character.isLowerCase(code)\n";

const UTIL_NON_JVM: &str = "package p\n\
\n\
internal actual fun <T> Collection<T>.toImmutableList(): List<T> = toList()\n";

const SPECS: &str = "package p\n\
\n\
class Lexer(val r: Reader) {\n\
  fun nextToken(): Token = Token()\n\
}\n\
\n\
class AnnotationSpec {\n\
  class Builder {\n\
    val members: MutableList<CodeBlock> = mutableListOf()\n\
    fun build(): AnnotationSpec = AnnotationSpec()\n\
  }\n\
  companion object {\n\
    fun builder(s: Lexer): Builder = Builder()\n\
  }\n\
}\n\
\n\
class CodeBlock {\n\
  fun isEmpty(): Boolean = true\n\
  class Builder {\n\
    fun isEmpty(): Boolean = false\n\
    fun build(): CodeBlock = CodeBlock()\n\
  }\n\
}\n\
\n\
class CodeWriter {\n\
  fun emitCode(codeBlock: CodeBlock, isConstantContext: Boolean = false) = 1\n\
  fun emitCode(format: String, vararg args: Any?) = 2\n\
  fun addModifiers(vararg modifiers: KModifier): CodeWriter = this\n\
  fun addModifiers(modifiers: Iterable<KModifier>): CodeWriter = this\n\
  fun go(modifiers: Array<KModifier>) {\n\
    emitCode(\"%L\", 1)\n\
    emitCode(CodeBlock())\n\
    addModifiers(*modifiers)\n\
  }\n\
}\n\
\n\
internal inline fun buildCodeString(builderAction: CodeWriter.() -> Unit): String = \"\"\n\
internal fun buildCodeString(codeWriter: CodeWriter, builderAction: CodeWriter.() -> Unit): String = \"\"\n";

const CALLERS: &str = "package p\n\
\n\
class Klaxon(builder: AnnotationSpec.Builder) {\n\
  val lexer = Lexer(reader)\n\
  val members: List<CodeBlock> = builder.members.toImmutableList()\n\
  private fun alreadyEscaped() = true\n\
  fun go(c: Char, block: CodeBlock, writer: CodeWriter, s: String) {\n\
    lexer.nextToken()\n\
    AnnotationSpec.builder(lexer).build()\n\
    val b = AnnotationSpec.builder(lexer)\n\
    b.build()\n\
    c.isJavaIdentifierStart()\n\
    block.isEmpty()\n\
    buildCodeString(writer) { }\n\
    if (!alreadyEscaped()) return\n\
    Character.isLowerCase(c)\n\
    s.toImmutableList()\n\
  }\n\
}\n";

#[test]
fn kotlin_fields_extensions_builders_and_arguments_resolve_as_the_source_writes() {
    let (_dir, report) = analyzed(&[
        ("src/commonMain/kotlin/p/Util.kt", UTIL_COMMON),
        ("src/jvmMain/kotlin/p/Util.jvm.kt", UTIL_JVM),
        ("src/nonJvmMain/kotlin/p/Util.nonJvm.kt", UTIL_NON_JVM),
        ("src/jvmMain/kotlin/p/Specs.kt", SPECS),
        ("src/jvmMain/kotlin/p/Klaxon.kt", CALLERS),
    ]);
    let callers = "src/jvmMain/kotlin/p/Klaxon.kt";
    let specs = "src/jvmMain/kotlin/p/Specs.kt";
    let in_tree = Some(CallResolution::InTree);
    let one = |line: u32, leaf: &str| edge(&report, callers, line, leaf).expect(leaf);

    // A field constructed into: `val lexer = Lexer(reader)` holds a `Lexer`.
    assert_eq!(one(8, "nextToken").0, format!("{specs}::Lexer::nextToken"));
    // The expect/actual pair: the `actual` of the caller's own source set,
    // through a field path whose type (`List`) the tree does not declare.
    assert_eq!(
        one(5, "toImmutableList"),
        (
            "src/jvmMain/kotlin/p/Util.jvm.kt::toImmutableList".into(),
            in_tree,
            None
        )
    );
    assert_eq!(one(17, "toImmutableList").1, in_tree);
    // The `Builder` beside the factory, chained and through a named value.
    assert_eq!(
        one(9, "build").0,
        format!("{specs}::AnnotationSpec::Builder::build")
    );
    assert_eq!(
        one(11, "build").0,
        format!("{specs}::AnnotationSpec::Builder::build")
    );
    // Two extensions of one name in one file, told apart by the receiver's
    // written type and named by line.
    assert_eq!(
        one(12, "isJavaIdentifierStart"),
        (
            "src/jvmMain/kotlin/p/Util.jvm.kt::isJavaIdentifierStart".into(),
            in_tree,
            Some(4)
        )
    );
    // A type's own member outranks the member of a class nested in it.
    assert_eq!(one(13, "isEmpty").0, format!("{specs}::CodeBlock::isEmpty"));
    // A trailing lambda is the second argument.
    assert_eq!(one(14, "buildCodeString").2, Some(38));
    // `!alreadyEscaped()` calls `alreadyEscaped`.
    assert_eq!(one(15, "alreadyEscaped").1, in_tree);
    // A foreign type named as the receiver reaches no extension here.
    assert_ne!(one(16, "isLowerCase").1, in_tree);

    let own = |line: u32, leaf: &str| edge(&report, specs, line, leaf).expect(leaf);
    // `vararg args` and `= false` are not parameters of their own: a String
    // literal and a construction each name their overload.
    assert_eq!(own(31, "emitCode").2, Some(27));
    assert_eq!(own(32, "emitCode").2, Some(26));
    // A spread reaches only the variadic.
    assert_eq!(own(33, "addModifiers").2, Some(28));
}
