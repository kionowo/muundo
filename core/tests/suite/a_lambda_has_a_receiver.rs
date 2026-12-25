//! A Kotlin lambda with a receiver: `buildCodeBlock { add("x") }`,
//! `CodeBlock.builder().apply { add("x") }`, `with(b) { add("x") }`. The bare
//! call inside reaches the receiver's member, as Kotlin resolves it: a local
//! first, then the innermost receiver outward, then the class's own `this`.

use muundo_core::models::CallResolution;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-kotlin-receiver-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn analyzed(files: &[(&str, &str)]) -> muundo_core::models::AnalysisReport {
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
    let _ = std::fs::remove_dir_all(&dir);
    report
}

/// The edge at a line whose callee's last segment is `leaf`: `(callee,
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
        .find(|e| e.callee.rsplit(['.', ':']).next() == Some(leaf))
        .map(|e| (e.callee.clone(), e.resolution, e.declaration_line))
}

const CODE: &str = "package p\n\
\n\
class CodeBlock {\n\
  class Builder {\n\
    fun add(format: String): Builder = this\n\
    fun build(): CodeBlock = CodeBlock()\n\
  }\n\
  companion object {\n\
    fun builder(): Builder = Builder()\n\
  }\n\
}\n\
\n\
class TypeSpec {\n\
  class Builder {\n\
    fun add(a: Int, b: Int): Builder = this\n\
    fun build(): TypeSpec = TypeSpec()\n\
  }\n\
}\n\
\n\
inline fun buildCodeBlock(builderAction: CodeBlock.Builder.() -> Unit): CodeBlock =\n\
  CodeBlock.builder().apply(builderAction).build()\n";

// Lines of CALLER, counted from 1.
const CALLER: &str = "package p\n\
\n\
class FunSpec {\n\
  fun add(a: Int, b: Int, c: Int) {}\n\
  fun build(): FunSpec = this\n\
  fun one(): CodeBlock = buildCodeBlock {\n\
    add(\"\\n\")\n\
    build()\n\
  }\n\
  fun two() = CodeBlock.builder().apply {\n\
    add(\"x\")\n\
  }\n\
  fun three(b: CodeBlock.Builder) = with(b) {\n\
    add(\"x\")\n\
  }\n\
  fun four() = buildCodeBlock {\n\
    add(1, 2, 3)\n\
  }\n\
  fun five(x: String) = x.also {\n\
    add(1, 2, 3)\n\
  }\n\
  fun six() = buildCodeBlock {\n\
    fun add(s: String) {}\n\
    add(\"local\")\n\
  }\n\
  fun seven() = buildCodeBlock {\n\
    this@FunSpec.add(1, 2, 3)\n\
  }\n\
  fun eight(t: TypeSpec.Builder) = with(t) {\n\
    buildCodeBlock {\n\
      add(\"s\")\n\
      add(1, 2)\n\
    }\n\
  }\n\
}\n";

fn report() -> muundo_core::models::AnalysisReport {
    analyzed(&[("src/CodeBlock.kt", CODE), ("src/FunSpec.kt", CALLER)])
}

const F: &str = "src/FunSpec.kt";

#[test]
fn a_bare_call_in_a_declared_receiver_lambda_reaches_the_receiver() {
    let r = report();
    let add = edge(&r, F, 7, "add").expect("an edge for add at line 7");
    assert!(add.0.ends_with("CodeBlock::Builder::add"), "{add:?}");
    let build = edge(&r, F, 8, "build").expect("an edge for build at line 8");
    assert!(build.0.ends_with("CodeBlock::Builder::build"), "{build:?}");
}

#[test]
fn apply_on_a_factory_call_reaches_what_the_factory_returns() {
    let r = report();
    let add = edge(&r, F, 11, "add").expect("an edge for add at line 11");
    assert!(add.0.ends_with("CodeBlock::Builder::add"), "{add:?}");
}

#[test]
fn with_on_a_typed_parameter_reaches_the_parameters_type() {
    let r = report();
    let add = edge(&r, F, 14, "add").expect("an edge for add at line 14");
    assert!(add.0.ends_with("CodeBlock::Builder::add"), "{add:?}");
}

#[test]
fn an_arity_the_receiver_cannot_take_goes_to_the_class() {
    let r = report();
    let add = edge(&r, F, 17, "add").expect("an edge for add at line 17");
    assert!(add.0.ends_with("FunSpec::add"), "{add:?}");
}

#[test]
fn also_gives_it_and_no_receiver() {
    let r = report();
    let add = edge(&r, F, 20, "add").expect("an edge for add at line 20");
    assert!(add.0.ends_with("FunSpec::add"), "{add:?}");
}

#[test]
fn a_local_function_wins_over_the_receiver() {
    let r = report();
    if let Some(add) = edge(&r, F, 24, "add") {
        assert!(!add.0.contains("CodeBlock::Builder"), "{add:?}");
    }
}

#[test]
fn a_labelled_this_keeps_the_outer_class() {
    let r = report();
    let add = edge(&r, F, 27, "add").expect("an edge for add at line 27");
    assert!(add.0.ends_with("FunSpec::add"), "{add:?}");
}

#[test]
fn the_innermost_receiver_that_takes_the_call_answers() {
    let r = report();
    let inner = edge(&r, F, 31, "add").expect("an edge for add at line 31");
    assert!(inner.0.ends_with("CodeBlock::Builder::add"), "{inner:?}");
    let outer = edge(&r, F, 32, "add").expect("an edge for add at line 32");
    assert!(outer.0.ends_with("TypeSpec::Builder::add"), "{outer:?}");
}

/// KotlinPoet's `toString`: `buildCodeString { emit(this, null) }`. The
/// lambda's receiver is a `CodeWriter`, whose `emit` takes a `String`; `this`
/// is the `CodeWriter`, which no `String` parameter takes, so Kotlin goes
/// outward to the class's own `emit(CodeWriter, String?)`.
#[test]
fn a_receiver_member_that_cannot_take_this_passes_the_call_outward() {
    let writer = "package p\n\
\n\
class CodeWriter {\n\
  fun emit(s: String, nonWrapping: Boolean = false): CodeWriter = this\n\
}\n\
\n\
fun buildCodeString(builderAction: CodeWriter.() -> Unit): String = \"\"\n";
    let spec = "package p\n\
\n\
class TypeSpec {\n\
  fun emit(codeWriter: CodeWriter, enclosingName: String?) {}\n\
  override fun toString(): String = buildCodeString { emit(this, null) }\n\
  fun label(): String = buildCodeString { emit(\"x\", true) }\n\
}\n";
    let r = analyzed(&[("src/CodeWriter.kt", writer), ("src/TypeSpec.kt", spec)]);
    let own = edge(&r, "src/TypeSpec.kt", 5, "emit").expect("an edge for emit at line 5");
    assert!(own.0.ends_with("TypeSpec::emit"), "{own:?}");
    let writer = edge(&r, "src/TypeSpec.kt", 6, "emit").expect("an edge for emit at line 6");
    assert!(writer.0.ends_with("CodeWriter::emit"), "{writer:?}");
}

/// klaxon's parser: `with(stateMachine) { put(…) }`, where `stateMachine` is
/// a property with no written type, filled by a construction.
#[test]
fn with_on_a_constructed_property_reaches_the_constructed_type() {
    let machine = "package p\n\
\n\
class StateMachine(val streaming: Boolean) {\n\
  fun put(status: Int, processor: (Int) -> Int) {}\n\
}\n";
    let parser = "package p\n\
\n\
class Parser(streaming: Boolean) {\n\
  private val stateMachine = StateMachine(streaming)\n\
  fun put(a: Int, b: Int, c: Int) {}\n\
  init {\n\
    with(stateMachine) {\n\
      put(1, { it })\n\
    }\n\
  }\n\
}\n";
    let r = analyzed(&[("src/StateMachine.kt", machine), ("src/Parser.kt", parser)]);
    let put = edge(&r, "src/Parser.kt", 8, "put").expect("an edge for put at line 8");
    assert!(put.0.ends_with("StateMachine::put"), "{put:?}");
}

/// klaxon's `JsonReader`: `lexer.nextToken()` in a method above the property
/// `val lexer = Lexer(reader)` that types it, and `obj?.int(n)`, a safe call,
/// which reaches what `obj.int(n)` reaches.
#[test]
fn a_property_declared_below_and_a_safe_call_keep_their_receiver() {
    let source = "package p\n\
\n\
class Lexer(r: String) {\n\
  fun nextToken(): Int = 1\n\
}\n\
class JsonObject {\n\
  fun int(n: String): Int = 1\n\
}\n\
class Holder {\n\
  val lexer = 1\n\
}\n\
class JsonReader(val reader: String) {\n\
  fun one() = lexer.nextToken()\n\
  fun three(lexer: Any) { lexer.nextToken() }\n\
  fun four(other: Holder) = other.lexer.nextToken()\n\
  val lexer = Lexer(reader)\n\
  val obj: JsonObject? = null\n\
  fun two() = obj?.int(\"x\")\n\
}\n";
    let r = analyzed(&[("src/A.kt", source)]);
    let below = edge(&r, "src/A.kt", 13, "nextToken").expect("nextToken at line 13");
    assert!(below.0.ends_with("Lexer::nextToken"), "{below:?}");
    let safe = edge(&r, "src/A.kt", 18, "int").expect("int at line 18");
    assert!(safe.0.ends_with("JsonObject::int"), "{safe:?}");
    if let Some(shadowed) = edge(&r, "src/A.kt", 14, "nextToken") {
        assert!(
            !shadowed.0.ends_with("Lexer::nextToken"),
            "a parameter shadows: {shadowed:?}"
        );
    }
    if let Some(path) = edge(&r, "src/A.kt", 15, "nextToken") {
        assert!(
            !path.0.ends_with("Lexer::nextToken"),
            "another object's property: {path:?}"
        );
    }
}

/// A class's property types its own class, not every class in the file: `B`
/// reaches a `lexer` it inherits from a base outside the tree, which `A`'s
/// `val lexer = Lexer(r)` says nothing about.
#[test]
fn a_property_does_not_type_another_classs_name() {
    let source = "package p\n\
\n\
class Lexer(r: String) {\n\
  fun nextToken(): Int = 1\n\
}\n\
class A(r: String) {\n\
  val lexer = Lexer(r)\n\
}\n\
class B : java.io.StringReader(\"x\") {\n\
  fun f() = lexer.nextToken()\n\
}\n";
    let r = analyzed(&[("src/A.kt", source)]);
    if let Some(other) = edge(&r, "src/A.kt", 10, "nextToken") {
        assert!(!other.0.ends_with("Lexer::nextToken"), "{other:?}");
    }
}

/// klaxon's `JsonArray`: `mapChildren { it.string(id) }`, where
/// `mapChildren(block: (JsonObject) -> T)` hands the lambda a `JsonObject` as
/// `it`; and `x.let { it.f() }`, where `it` is `x`.
#[test]
fn it_has_the_type_the_function_type_names() {
    let source = "package p\n\
\n\
class JsonObject {\n\
  fun string(id: String): String? = null\n\
}\n\
class JsonArray(val items: List<Any?>) {\n\
  fun <T> mapChildren(block: (JsonObject) -> T): List<T> = listOf()\n\
  fun string(id: String) = mapChildren { it.string(id) }\n\
  fun viaLet(o: JsonObject) = o.let { it.string(\"x\") }\n\
  fun nested() = mapChildren { listOf(1).map { n -> it.string(\"y\") } }\n\
  fun named() = mapChildren { it -> it.string(\"z\") }\n\
  fun unknown() = items.forEach { it.string(\"w\") }\n\
}\n";
    // klaxon's tests declare a `mapChildren()` taking no lambda: no trailing
    // lambda can be passed to it, so it does not make the call ambiguous.
    let homonym = "package p\n\nclass KlaxonTest {\n  fun mapChildren() {}\n}\n";
    let r = analyzed(&[("src/J.kt", source), ("test/KlaxonTest.kt", homonym)]);
    let typed = edge(&r, "src/J.kt", 8, "string").expect("line 8");
    assert!(typed.0.ends_with("JsonObject::string"), "{typed:?}");
    let via_let = edge(&r, "src/J.kt", 9, "string").expect("line 9");
    assert!(via_let.0.ends_with("JsonObject::string"), "{via_let:?}");
    let nested = edge(&r, "src/J.kt", 10, "string").expect("line 10");
    assert!(
        nested.0.ends_with("JsonObject::string"),
        "an inner lambda with its own parameter is looked through: {nested:?}"
    );
    if let Some(named) = edge(&r, "src/J.kt", 11, "string") {
        assert!(
            !named.0.ends_with("JsonObject::string"),
            "an explicit `it` is a parameter of its own: {named:?}"
        );
    }
    if let Some(unknown) = edge(&r, "src/J.kt", 12, "string") {
        assert!(
            !unknown.0.ends_with("JsonObject::string"),
            "forEach is not declared here: {unknown:?}"
        );
    }
}

/// KotlinPoet's `JvmAnnotations.kt`: inside `fun PropertySpec.Builder.transient()
/// = addAnnotation(…)` the extension's receiver is `this`, and a bare call
/// reaches its member before the class or file around it.
#[test]
fn an_extension_function_s_receiver_answers_a_bare_call() {
    let spec = "package p\n\
\n\
class PropertySpec {\n\
  class Builder {\n\
    fun addAnnotation(name: String): Builder = this\n\
  }\n\
}\n";
    let ext = "package p\n\
\n\
fun addAnnotation(a: Int, b: Int) {}\n\
fun PropertySpec.Builder.transient(): PropertySpec.Builder = addAnnotation(\"Transient\")\n\
fun PropertySpec.Builder.both(): PropertySpec.Builder {\n\
  addAnnotation(1, 2)\n\
  return this\n\
}\n";
    let r = analyzed(&[
        ("src/PropertySpec.kt", spec),
        ("src/JvmAnnotations.kt", ext),
    ]);
    let member = edge(&r, "src/JvmAnnotations.kt", 4, "addAnnotation").expect("line 4");
    assert!(
        member.0.ends_with("PropertySpec::Builder::addAnnotation"),
        "{member:?}"
    );
    // Two arguments: the receiver's member cannot take them, and the
    // top-level function of the file can.
    let top = edge(&r, "src/JvmAnnotations.kt", 6, "addAnnotation").expect("line 6");
    assert!(!top.0.contains("Builder"), "{top:?}");
}

/// `addAnnotation(Strictfp::class)` names the `KClass<*>` overload, not the
/// `Class<*>` or `ClassName` one; and a `KClass<*>?` argument still fits a
/// `KClass<*>?` parameter — the type arguments before the `?` are stripped.
#[test]
fn a_class_reference_is_a_kclass() {
    let source = "package p\n\
\n\
import kotlin.reflect.KClass\n\
class ClassName\n\
class Builder {\n\
  fun addAnnotation(annotation: ClassName): Builder = this\n\
  fun addAnnotation(annotation: Class<*>): Builder = this\n\
  fun addAnnotation(annotation: KClass<*>): Builder = this\n\
  fun strict(): Builder = addAnnotation(Strictfp::class)\n\
  fun paths(kc: KClass<*>?) = paths(kc, 1)\n\
  fun paths(kc: KClass<*>?, depth: Int): Int = depth\n\
}\n";
    let r = analyzed(&[("src/B.kt", source)]);
    let strict = edge(&r, "src/B.kt", 9, "addAnnotation").expect("line 9");
    assert_eq!(strict.2, Some(8), "the KClass overload: {strict:?}");
    let nullable = edge(&r, "src/B.kt", 10, "paths").expect("line 10");
    assert_eq!(
        nullable.2,
        Some(11),
        "KClass<*>? fits KClass<*>?: {nullable:?}"
    );
}
