//! Kotlin's class delegation: `class JsonObject(val map: MutableMap<…>) :
//! MutableMap<…> by map`. The compiler writes a forwarding method for every
//! member of the interface into the class, with no source line of its own, so
//! a call to `get` on a `JsonObject` — or a bare `get` inside it — reaches the
//! class and no function the source writes. Only where the class declares no
//! member of that name itself, and only for an abstract member of a standard
//! interface: one the tree declares keeps its own member as the answer.

use muundo_core::models::CallResolution;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-kotlin-delegation-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// The edge at a line whose callee's last segment, or the name the source
/// wrote, is `leaf`: `(callee, resolution)`.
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
        .find(|e| {
            e.callee.rsplit(['.', ':']).next() == Some(leaf) || e.wrote.as_deref() == Some(leaf)
        })
        .map(|e| (e.callee.clone(), e.resolution, e.declaration_line))
}

const SOURCE: &str = "package p\n\
fun JsonObject(m: Map<String, Any?>): JsonObject = JsonObject(m.toMutableMap())\n\
data class JsonObject(val map: MutableMap<String, Any?>) : MutableMap<String, Any?> by map {\n\
  fun obj(name: String): JsonObject? = get(name) as JsonObject?\n\
  fun has(name: String) = containsKey(name)\n\
}\n\
class User {\n\
  fun go(o: JsonObject) {\n\
    o.get(\"x\")\n\
    o.obj(\"y\")\n\
  }\n\
}\n\
interface Shape {\n\
  fun area(): Double\n\
}\n\
class Square(s: Shape) : Shape by s\n\
fun use(q: Square) = q.area()\n\
class Plain : HashMap<String, Int>() {\n\
  fun one() = get(\"k\")\n\
}\n";

#[test]
fn a_member_the_class_delegates_reaches_the_class() {
    let dir = scratch();
    std::fs::write(dir.join("Json.kt"), SOURCE).unwrap();
    let r = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&dir);
    let class = "Json.kt::JsonObject";
    let bare = edge(&r, "Json.kt", 4, "get").expect("get at line 4");
    assert_eq!(bare.0, class, "{bare:?}");
    assert_eq!(
        bare.2,
        Some(3),
        "the class, not the factory sharing its name"
    );
    let contains = edge(&r, "Json.kt", 5, "containsKey").expect("containsKey at line 5");
    assert_eq!(contains.0, class, "{contains:?}");
    let on_a_typed = edge(&r, "Json.kt", 9, "get").expect("o.get at line 9");
    assert_eq!(on_a_typed.0, class, "{on_a_typed:?}");
    let own = edge(&r, "Json.kt", 10, "obj").expect("o.obj at line 10");
    assert_eq!(own.0, "Json.kt::JsonObject::obj", "{own:?}");
    // An interface the tree declares keeps the hierarchy's answer: the
    // member that runs through the delegate.
    let area = edge(&r, "Json.kt", 17, "area").expect("q.area at line 17");
    assert_eq!(area.0, "Json.kt::Shape::area", "{area:?}");
    if let Some(inherited) = edge(&r, "Json.kt", 19, "get") {
        assert_ne!(
            inherited.0, "Json.kt::Plain",
            "inheritance is not delegation"
        );
    }
}
