//! Taint-reachability analysis (Tranche 3 §M1).
//!
//! Classifies each entity as a possible entry point for attacker-controlled
//! input (HTTP handler, top-level parser, CLI main, event subscriber) and
//! computes the set of entities reachable from any entry point via the
//! call graph.
//!
//! # Why this matters
//!
//! Several rules in a downstream code-review engine (no-guard recursion,
//! the proto-pollution family, the SQL/command injection family) fire on
//! syntactic shapes that *look* vulnerable but whose real-world impact
//! depends on whether attacker input can reach the flagged code. A
//! recursive `flatten()` in `sqlparse` is a DoS vector because the input
//! is a user-supplied SQL string; the structurally-identical
//! `Blueprint.register()` in Flask internals is not, because the input
//! is developer-controlled at import time.
//!
//! The reachability pass runs after `resolve_call_edges`, when each edge's
//! `callee` has been canonicalised to a qualified name and matched against
//! `entities[i].qualified_name`. We BFS outward from every entry-point
//! entity and return the set of `qualified_name` strings in the cone.
//!
//! # Entry-point classification
//!
//! Entry-point detection today is name-based (conservative, language-
//! agnostic): any entity whose unqualified name matches a parser /
//! deserialiser / codec / renderer verb, or whose file path / source
//! snippet bears an HTTP-framework decorator pattern, is marked. This is
//! the same shape as the heuristic taint-reachability check a consumer
//! runs, but now it produces a real reachability set instead of per-query
//! name checks — a callee several hops away from a parser gets flagged
//! transitively.
//!
//! Later milestones (§M2 use-def chains, §M3 argument-flow) will refine
//! *which* inputs are tainted; §M1 answers the prior question of whether
//! any taint could plausibly reach the site at all.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

use crate::models::{CallEdge, Entity, EntryPointKind, NonProductionReason};

/// Name-based entry-point classifier. Matches the unqualified entity name
/// against a fixed vocabulary per kind. Case-insensitive, word-boundary-aware
/// enough for the naming conventions observed in the benchmark corpus.
///
/// Returns the most specific kind when multiple match; `None` otherwise.
pub fn classify_entry_point(entity: &Entity) -> Option<EntryPointKind> {
    // Pass the ORIGINAL-CASE name to the word-based matchers — they split on
    // camelCase boundaries, so pre-lowercasing would erase them. The
    // lowercased form is only used for the whole-name CLI checks.
    let raw = entity.name.as_str();
    let name = entity.name.to_ascii_lowercase();

    // `handle event …` is the SPECIFIC shape and must be answered before the
    // generic route vocabulary, which claims every leading `handle`. Without
    // this the `handle event` arm of `is_event_handler_name` was unreachable —
    // `handleEventBatch` came back as an HttpRoute, contradicting the
    // "most specific kind" rule this function states. The reachable SET is
    // unaffected either way (every kind seeds equally); the reported KIND is
    // what was wrong.
    if is_handle_event_name(raw) {
        return Some(EntryPointKind::EventHandler);
    }

    if is_http_route_name(raw) || http_route_in_source(entity) {
        return Some(EntryPointKind::HttpRoute);
    }

    if is_parser_name(raw) {
        return Some(EntryPointKind::Parser);
    }

    // CLI entry points.
    if name == "main" || name == "cli" || name == "run_cli" || name == "run_main" {
        return Some(EntryPointKind::Cli);
    }

    if is_event_handler_name(raw) {
        return Some(EntryPointKind::EventHandler);
    }

    None
}

/// Split an identifier into lowercased WORDS on `_`/`-` and camelCase
/// boundaries, so `parse_token`, `parseToken`, and `parseTOKEN` all yield a
/// leading word `parse`. The name matchers below were underscore-anchored
/// only, which SILENTLY missed every camelCase / PascalCase name — i.e. the
/// majority of JS/TS/Java/C#/Go/Rust identifiers — leaving those languages
/// with almost no entry-point detection despite the "language-agnostic" claim.
/// This does NOT widen the verb vocabulary; it applies the SAME vocabulary to
/// camelCase names too.
fn identifier_words(name: &str) -> Vec<String> {
    let chars: Vec<char> = name.chars().collect();
    let mut words: Vec<String> = Vec::new();
    let mut cur = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if c == '_' || c == '-' {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            continue;
        }
        // camelCase boundary: a lowercase/digit followed by an uppercase.
        // No separator check is needed: a `_` or `-` takes the branch above,
        // which empties `cur`, so the push below is already a no-op after one.
        if i > 0 && c.is_uppercase() && !chars[i - 1].is_uppercase() && !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
        }
        cur.push(c.to_ascii_lowercase());
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

/// Whether a name reads as an HTTP handler: two or more words, with a route
/// word (`handle`, `route`, `view`, …) at the head or the tail.
fn is_http_route_name(name: &str) -> bool {
    // Leading word (handler/route/…) or trailing word (…_handler/…Handler).
    const HEAD: &[&str] = &["handle", "route", "endpoint", "view", "controller"];
    const TAIL: &[&str] = &["handler", "route", "endpoint", "view", "controller"];
    let words = identifier_words(name);
    if words.len() < 2 {
        return false;
    }
    HEAD.contains(&words[0].as_str()) || TAIL.contains(&words[words.len() - 1].as_str())
}

/// The fixed route markers looked for in a lowercased source snippet: Java and
/// C# verb annotations, Rust verb attributes, and the Express / Fastify
/// registration calls. A decorator on a freely-named receiver is
/// [`has_route_decorator`]'s job.
const ROUTE_MARKERS: &[&str] = &[
    "@get(",
    "@post(",
    "@put(",
    "@delete(",
    "@patch(",
    "#[get(",
    "#[post(",
    "#[put(",
    "#[delete(",
    "#[patch(",
    "app.get(",
    "app.post(",
    "router.get(",
    "router.post(",
    "fastify.get(",
    "fastify.post(",
];

/// Whether the entity's own source snippet carries an HTTP route marker.
fn http_route_in_source(entity: &Entity) -> bool {
    // Cheap substring match on the entity's own source snippet (capped at
    // 500 chars by the extractor). Catches `@app.route(...)`,
    // `@router.get(...)`, `#[get(...)]`, `router.get("/", ...)`, etc.
    // without needing per-language attribute parsers.
    let Some(src) = &entity.source_snippet else {
        return false;
    };
    let s = src.to_ascii_lowercase();
    has_route_decorator(&s) || ROUTE_MARKERS.iter().any(|marker| s.contains(marker))
}

/// Does the snippet carry a route decorator of the shape `@<receiver>.<verb>(`?
///
/// The receiver used to be ENUMERATED — `app`, `bp`, `router`, `fastify` — and
/// the receiver is the one part a developer names freely. A FastAPI service
/// written `api = FastAPI()` with `@api.get("/x")` matched nothing: no entry
/// point, an EMPTY reachable set, and a report saying the whole project was
/// dead code. The verb is not free: a router registers `get`, `post`, `route`
/// and their siblings, whatever the object is called.
///
/// `mock` is excluded by name because `@mock.patch(...)` is the one common
/// decorator that collides with an HTTP verb, and marking every mocked
/// function an entry point would seed taint through half a test suite.
fn has_route_decorator(lowercased: &str) -> bool {
    const VERBS: &[&str] = &[
        "route",
        "get",
        "post",
        "put",
        "delete",
        "patch",
        "head",
        "options",
        "websocket",
    ];
    for (at, _) in lowercased.match_indices('@') {
        let rest = &lowercased[at + 1..];
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.'))
            .unwrap_or(rest.len());
        let (head, tail) = rest.split_at(end);
        let Some((receiver, verb)) = head.rsplit_once('.') else {
            continue;
        };
        if receiver.is_empty() || receiver.rsplit('.').next() == Some("mock") {
            continue;
        }
        if VERBS.contains(&verb) && tail.starts_with('(') {
            return true;
        }
    }
    false
}

/// Whether a name reads as a parser of external input: one of the exact ingest
/// verbs, or a multi-word name whose leading word is one.
fn is_parser_name(name: &str) -> bool {
    // Whole-name matches first (tight). Deliberately limited to verbs that
    // denote INGESTING/DECODING attacker-supplied input. Generic graph/visitor
    // verbs (`render`, `visit`, `walk`, `traverse`, `transform`, `interpret`,
    // `evaluate`) were removed: they match a large amount of ordinary code and
    // seeded reachability far too broadly, poisoning rule precision.
    //
    // OUTPUT-only serializers (`dump`/`dumps`, `encode`, `serialize`,
    // `marshal`, `flatten`) are also EXCLUDED: they emit, they do not read
    // external input, so they are not entry points. Their INVERSES that
    // ingest (`decode`, `deserialize`, `unmarshal`, `unflatten`) are kept.
    // A serializer only counts if separate SOURCE evidence proves it ingests
    // input — which name-matching alone cannot show.
    const EXACT: &[&str] = &[
        "parse",
        "parseall",
        "parse_all",
        "load",
        "loads",
        "load_all",
        "decode",
        "deserialize",
        "tokenize",
        "lex",
        "compile",
        "unmarshal",
        "unflatten",
    ];
    let lower = name.to_ascii_lowercase();
    if EXACT.iter().any(|&e| e == lower) {
        return true;
    }
    // MULTI-WORD names whose LEADING word is an ingest verb: `parse_token`,
    // `parseToken`, `loadConfig`, `decodePayload`. A single-word name like
    // `parser`/`loader` has no leading-verb split, so it is NOT matched (only
    // the exact verb in EXACT is). This replaces the underscore-only prefix
    // match, which missed every camelCase name.
    const VERB_ROOTS: &[&str] = &[
        "parse",
        "load",
        "loads",
        "decode",
        "deserialize",
        "tokenize",
        "lex",
        "compile",
    ];
    let words = identifier_words(name);
    words.len() >= 2 && VERB_ROOTS.contains(&words[0].as_str())
}

/// `handle_event*` / `handleEvent*` — the two-word shape that outranks the
/// generic `handle` of the route vocabulary. Split out so the precedence is
/// visible where the decision is taken.
fn is_handle_event_name(name: &str) -> bool {
    let words = identifier_words(name);
    words.len() >= 2 && words[0] == "handle" && words[1] == "event"
}

/// Whether a name reads as an event handler: `on <x>`, `handle event …`, or a
/// handler noun (`webhook`, `consumer`, …) as a whole word.
fn is_event_handler_name(name: &str) -> bool {
    // `on*` / `handleEvent*` prefixes, or one of the handler nouns as a WHOLE
    // WORD — matched on the word split so both `on_message`/`onMessage` and
    // `kafka_consumer`/`kafkaConsumer` classify, while a single-word
    // `iceconsumer` / `online` does not (it is one word ≠ the noun).
    const NOUNS: &[&str] = &["webhook", "subscriber", "consumer", "listener"];
    let words = identifier_words(name);
    if words.is_empty() {
        return false;
    }
    // `on <x>` (2+ words starting with `on`) or `handle event …`. The latter is
    // decided earlier, in `classify_entry_point`, because the route vocabulary
    // would otherwise claim it first; kept here so this predicate answers the
    // same question on its own.
    if words.len() >= 2 && words[0] == "on" {
        return true;
    }
    if is_handle_event_name(name) {
        return true;
    }
    words.iter().any(|w| NOUNS.contains(&w.as_str()))
}

/// Compute the set of entity `qualified_name`s reachable from any entry-point
/// entity via the directed call graph (`call_edges[i].caller ->
/// call_edges[i].callee`).
///
/// Returns an empty set when `entities` is empty, when no entity is
/// classified as an entry point, or when the call graph is disconnected
/// from every entry point.
///
/// Complexity: O(V + E). One BFS queued from the entry-point seeds.
pub fn compute_reachability(entities: &[Entity], edges: &[CallEdge]) -> HashSet<String> {
    compute_reachability_through(entities, edges, &crate::dispatch::Dispatch::new())
}

/// [`compute_reachability`], following DISPATCH as well: a declared method
/// reached reaches each implementation [`crate::dispatch`] derives for it —
/// `BytecodeCache::load_bytecode` the `load_bytecode` of each cache deriving
/// from it, `DiffHook::finish` each hook's. The call edges are not touched.
pub(crate) fn compute_reachability_through(
    entities: &[Entity],
    edges: &[CallEdge],
    dispatch: &crate::dispatch::Dispatch,
) -> HashSet<String> {
    if entities.is_empty() {
        return HashSet::new();
    }

    // The reachability projection contains ONLY real entity qualified names —
    // never a raw unresolved external callee string (`os.system`, a bare import
    // target, …). Those stay in `AnalysisReport.call_edges` for provenance; here
    // we gate every enqueue/insert on membership in the valid-entity set.
    let valid: HashSet<&str> = entities.iter().map(|e| e.qualified_name.as_str()).collect();

    let mut out_edges = out_edges_by_caller(edges);
    for (declared, each) in dispatch {
        out_edges
            .entry(declared.as_str())
            .or_default()
            .extend(each.iter().map(String::as_str));
    }
    // WHAT A FUNCTION DEFINES is reached with it: `A::outer::run`, the
    // anonymous `Runnable` `outer` builds, has no call naming it. See
    // [`crate::defines`].
    let declared = crate::defines::of_entities(entities);
    let definers = crate::defines::definers(&declared);
    for (parent, children) in crate::defines::defined_by(&definers) {
        out_edges.entry(parent).or_default().extend(children);
    }
    let (mut reachable, mut queue) = entry_point_seeds(entities);

    // Standard BFS on a directed graph. Only entity qualified names enter the
    // reachable set — an unresolved external callee is skipped (it is not a
    // node in the entity graph), so it never appears in the projection.
    while let Some(current) = queue.pop_front() {
        if let Some(children) = out_edges.get(current.as_str()) {
            for &child in children {
                if valid.contains(child) && reachable.insert(child.to_string()) {
                    queue.push_back(child.to_string());
                }
            }
        }
    }

    reachable
}

/// Index edges by caller qualified name for O(1) expansion.
fn out_edges_by_caller(edges: &[CallEdge]) -> HashMap<&str, Vec<&str>> {
    let mut out_edges: HashMap<&str, Vec<&str>> = HashMap::new();
    for edge in edges {
        out_edges
            .entry(edge.caller.as_str())
            .or_default()
            .push(edge.callee.as_str());
    }
    out_edges
}

/// The BFS starting state: every entity that classifies as an entry point,
/// both in the reachable set and in the queue.
fn entry_point_seeds(entities: &[Entity]) -> (HashSet<String>, VecDeque<String>) {
    // Seed the queue with every entity that classifies as an entry point.
    // We mark the entry itself as reachable (a rule firing on the entry
    // function should also see it as reachable).
    let mut reachable: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    for ent in entities {
        if ent.entry_point.is_some() {
            let key = ent.qualified_name.clone();
            if reachable.insert(key.clone()) {
                queue.push_back(key);
            }
        }
    }
    (reachable, queue)
}

/// Files that should NOT seed reachability: tests, specs, fixtures,
/// examples, tutorials, conftest. An `@app.route` in Flask's own test
/// suite is a test fixture, not a production input path; propagating
/// taint from it pollutes the reachable set with internal callees the
/// rule should not fire on.
fn is_non_production_path(path: &str) -> bool {
    let p = path.replace('\\', "/").to_ascii_lowercase();

    // Directory NAMES, matched as whole path components.
    //
    // The previous form matched slash-delimited substrings (`"/tests/"`), which
    // needed a component in front of the directory — so `tests/x.py` would not
    // have matched while `src/tests/x.py` did. The component form fixes that
    // and is what runs now.
    //
    // **This function must be given a ROOT-RELATIVE path.** A component match
    // cannot tell a directory belonging to the project from one belonging to
    // whoever cloned it, so an absolute path drags in every ancestor: a
    // checkout under `~/examples/` or any directory named `tests` matched on
    // the ancestor and cleared EVERY entity in the project. Callers inside the
    // analyzer go through `classify_entry_points_under_root`, which strips the
    // canonical root first; `classify_entry_points` is for entities whose paths
    // are already relative.
    //
    // Two earlier comments here asserted the opposite — that what arrives is
    // "always absolute" and that this was safe — and cited a test named
    // `entity_paths_reaching_the_classifier_are_absolute` as having verified it
    // end to end. No such test has ever existed. The first half was true; the
    // conclusion drawn from it was the defect.
    const DIRS: &[&str] = &[
        "test",
        "tests",
        "spec",
        "specs",
        "__tests__",
        "__mocks__",
        "fixtures",
        "test-utils",
        "testing",
        "examples",
        "example",
        "tutorial",
        "tutorials",
        // Harnesses around the code rather than code: cargo's `benches/` and
        // cargo-fuzz's `fuzz/`. A `main` there is a benchmark driver, not an
        // input path, and it is no more production code than a test is.
        "bench",
        "benches",
        "fuzz",
    ];
    // Filename infixes: `app.test.js`, `app.spec.ts`.
    const INFIXES: &[&str] = &[".test.", ".spec."];

    let basename = p.rsplit('/').next().unwrap_or(&p);
    let mut components: Vec<&str> = p.split('/').collect();
    components.pop(); // the last component is the file, not a directory

    // pytest collects BOTH `test_*.py` and `*_test.py`; matching only the
    // `test_`-prefixed form let `pkg/api_test.py` seed a false taint cone
    // while the identically-shaped `pkg/api_test.go` was cleared.
    // `conftest.py` is non-production at any depth, including the repo root.
    components.iter().any(|c| DIRS.contains(c))
        || INFIXES.iter().any(|pat| basename.contains(pat))
        || basename.ends_with("_test.go")
        || (basename.ends_with(".py")
            && (basename.starts_with("test_") || basename.ends_with("_test.py")))
        || basename == "conftest.py"
}

/// Apply the classifier to every entity in place. Called by the analyzer
/// after entity collection and before `compute_reachability`.
///
/// Entities living in test / spec / fixture / example / tutorial paths
/// are deliberately NOT classified as entry points: those routes and
/// handlers exist to exercise the library, not to accept real external
/// input. If they seeded reachability, every internal helper transitively
/// called from a test would appear "reachable from an entry point", and
/// rules that gate on reachability would lose their precision.
pub fn classify_entry_points(entities: &mut [Entity]) {
    classify_entry_points_impl(entities, None)
}

/// Like [`classify_entry_points`], but reads each entity's path RELATIVE to
/// the analysis root.
///
/// The analyzer carries absolute paths on entities until the report is built,
/// so the classifier used to see the whole checkout path — every directory
/// above the project included. A project checked out at `~/examples/myapp` or
/// under any ancestor named `tests`, `spec`, `fixtures` or `tutorial` therefore
/// had EVERY entity classified as non-production: no entry point survived, the
/// BFS started nowhere, and `reachable_from_entry` came back empty for a whole
/// production codebase. Empty is also what a genuinely unreachable project
/// looks like, so nothing said the answer was wrong.
///
/// The path check itself is right; what was wrong is how much of the path it
/// was given. Stripping the root first asks the question the classifier means
/// to ask — "is this file part of the project's OWN test surface?" — and a real
/// `tests/` directory inside the project still answers yes.
pub fn classify_entry_points_under_root(entities: &mut [Entity], root: &Path) {
    classify_entry_points_impl(entities, Some(root))
}

/// Why `ent` is not production code, or `None` when it is.
///
/// One rule, two readers: entry-point classification skips what this names,
/// and the report's `production` scores leave it out. Two copies of "what is a
/// test" would drift, and the scores would then disagree with the reachable
/// set about the same function.
///
/// Asked of the path RELATIVE to `root` when one is known: a directory above
/// the checkout belongs to whoever cloned it, not to the project, and reading
/// it as part of the project's test surface silenced every entry point in
/// codebases living under an ancestor called `tests` or `examples`.
pub fn non_production_reason(ent: &Entity, root: Option<&Path>) -> Option<NonProductionReason> {
    let classified_path = match root {
        Some(root) => crate::source_path::root_relative(&ent.file_path, root),
        None => ent.file_path.clone(),
    };
    if is_non_production_path(&classified_path) {
        return Some(NonProductionReason::Path);
    }
    // Rust's INLINE test surface: `#[test]` / `#[cfg(test)] mod tests` inside
    // an otherwise production `src/*.rs`. The path cannot show it, so a test
    // helper named `parse_*` — or one carrying a route attribute, which the
    // extractor PRECLASSIFIES — became an entry point and seeded a taint cone
    // through everything the test suite calls.
    let marked = ent
        .metadata
        .get("test_context")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    marked.then_some(NonProductionReason::TestAttribute)
}

/// Record [`non_production_reason`] on every entity, reading paths relative to
/// the analysis root.
pub fn classify_non_production_under_root(entities: &mut [Entity], root: &Path) {
    for ent in entities.iter_mut() {
        ent.non_production = non_production_reason(ent, Some(root));
    }
    inherit_the_definers_test_status(entities);
}

/// An ANONYMOUS entity is test code where the function defining it is: the
/// lambda a `#[test]` or a `test_parse` hands to `map` is part of the test,
/// and its own name, `<lambda1>`, says nothing (decision 7 of the closures
/// plan). Only the anonymous: a named function nested in a test is judged by
/// what it says itself.
fn inherit_the_definers_test_status(entities: &mut [Entity]) {
    let inherited: Vec<(usize, NonProductionReason)> = {
        let declared = crate::defines::of_entities(entities);
        let definers = crate::defines::definers(&declared);
        let reasons: HashMap<&str, NonProductionReason> = entities
            .iter()
            .filter_map(|e| e.non_production.map(|r| (e.qualified_name.as_str(), r)))
            .collect();
        entities
            .iter()
            .enumerate()
            .filter(|(_, e)| e.non_production.is_none() && crate::parser::is_anonymous(e))
            .filter_map(|(at, e)| {
                let mut parent = definers.get(e.qualified_name.as_str())?;
                // Up through the anonymous: a lambda in a lambda in a test.
                while !reasons.contains_key(parent) {
                    let leaf = parent.rsplit("::").next().unwrap_or(parent);
                    if !crate::synthetic::is_anonymous_name(leaf) {
                        return None;
                    }
                    parent = definers.get(parent)?;
                }
                Some((at, reasons[parent]))
            })
            .collect()
    };
    for (at, reason) in inherited {
        entities[at].non_production = Some(reason);
    }
}

/// Classify every entity in place: non-production and lexically local entities
/// are cleared, an extractor's own classification is kept, and the rest are
/// classified by name and source. `root` makes the path rules root-relative.
fn classify_entry_points_impl(entities: &mut [Entity], root: Option<&Path>) {
    for ent in entities.iter_mut() {
        // Non-production FIRST — including entities the EXTRACTORS already
        // preclassified (JS/TS route registrations, Rust route attributes).
        // Skipping preclassified entities before this check let a route in
        // `tests/routes.js` keep its `HttpRoute` marker and seed a false
        // taint cone through everything the test suite calls.
        if non_production_reason(ent, root).is_some() {
            ent.entry_point = None;
            continue;
        }
        // Lexically local code — a C# local function, and anything else a
        // language nests inside a body — cannot be named from outside that
        // body. Entry-point classification is by NAME, so an uncalled local
        // called `ParseRequest` would otherwise seed a cone through everything
        // it touches, as if a caller outside could reach it. Ordinary
        // traversal is untouched: a genuine entry point that CALLS it still
        // makes it reachable.
        if ent
            .metadata
            .get("lexical_local")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            ent.entry_point = None;
            continue;
        }
        if ent.entry_point.is_some() {
            continue;
        }
        ent.entry_point = classify_entry_point(ent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An anonymous entity inside a test is test code; a named function
    /// nested in it is judged by what it says itself.
    #[test]
    fn an_anonymous_entity_inherits_its_definers_test_status() {
        let entity = |qn: &str, kind: crate::models::EntityKind, test: bool| {
            let mut e = ent(qn.rsplit("::").next().unwrap(), qn);
            e.entity_type = kind;
            e.file_path = "src/lib.rs".to_string();
            if test {
                e.metadata
                    .insert("test_context".to_string(), serde_json::Value::Bool(true));
            }
            if e.name.starts_with('<') {
                e.metadata
                    .insert("anonymous".to_string(), serde_json::Value::Bool(true));
            }
            e
        };
        use crate::models::EntityKind::Function;
        let mut entities = vec![
            entity("src/lib.rs::parses", Function, true),
            entity("src/lib.rs::parses::<closure#1>", Function, false),
            entity(
                "src/lib.rs::parses::<closure#1>::<closure#1>",
                Function,
                false,
            ),
            entity("src/lib.rs::parses::helper", Function, false),
            entity("src/lib.rs::run::<closure#1>", Function, false),
            entity("src/lib.rs::run", Function, false),
        ];
        classify_non_production_under_root(&mut entities, Path::new("/nowhere"));
        let test: Vec<bool> = entities
            .iter()
            .map(|e| e.non_production.is_some())
            .collect();
        assert_eq!(test, vec![true, true, true, false, false, false]);
    }
    use crate::models::EntityKind;

    fn ent(name: &str, qualified: &str) -> Entity {
        Entity {
            name: name.to_string(),
            qualified_name: qualified.to_string(),
            entity_type: EntityKind::Function,
            file_path: "src/x.py".to_string(),
            line_number: 1,
            end_line: None,
            source_snippet: None,
            content_digest: None,
            visibility: Default::default(),
            documented: None,
            non_production: None,
            metadata: Default::default(),
            body_features: None,
            entry_point: None,
            parameters: Vec::new(),
            returns_args: Vec::new(),
        }
    }

    fn edge(caller: &str, callee: &str) -> CallEdge {
        CallEdge {
            caller: caller.to_string(),
            callee: callee.to_string(),
            file_path: "src/x.py".to_string(),
            line_number: 1,
            resolution: None,
            resolved_by: None,
            placed_by: None,
            wrote: None,
            column: None,
            declaration_line: None,
            open_reason: None,
        }
    }

    fn ent_in(name: &str, path: &str) -> Entity {
        let mut e = ent(name, &format!("{path}::{name}"));
        e.file_path = path.to_string();
        e
    }

    fn ent_with_source(name: &str, snippet: &str) -> Entity {
        let mut e = ent(name, &format!("src/x.py::{name}"));
        e.source_snippet = Some(snippet.to_string());
        e
    }

    // ── Splitting an identifier into words ──────────────────────────────────

    #[test]
    fn an_identifier_splits_on_underscores_dashes_and_camel_humps() {
        // Everything below rests on this. The doc comment says the
        // underscore-only version "SILENTLY missed every camelCase name" —
        // which is most identifiers in JS, TS, Java, C#, Go and Rust.
        assert_eq!(identifier_words("parse_token"), ["parse", "token"]);
        assert_eq!(identifier_words("parse-token"), ["parse", "token"]);
        assert_eq!(identifier_words("parseToken"), ["parse", "token"]);
        assert_eq!(identifier_words("ParseToken"), ["parse", "token"]);
        assert_eq!(identifier_words("parse"), ["parse"]);
        assert_eq!(identifier_words(""), Vec::<String>::new());
    }

    #[test]
    fn a_run_of_capitals_stays_one_word() {
        // `parseHTTPResponse` must not shatter into p-a-r-s-e-h-t-t-p…: the
        // boundary is lower-then-upper, not "any uppercase". Getting this
        // wrong turns an acronym into a dozen one-letter words and the leading
        // verb stops matching.
        assert_eq!(
            identifier_words("parseHTTPResponse"),
            ["parse", "httpresponse"]
        );
        assert_eq!(identifier_words("HTTPHandler"), ["httphandler"]);
    }

    #[test]
    fn separators_never_produce_empty_words() {
        // A leading, trailing or doubled separator must not leave a blank word
        // in the list — an empty first word would fail every leading-verb
        // check and silently disable the classifier for those names.
        for name in [
            "_parse_token",
            "parse__token",
            "parse_token_",
            "--parse--token--",
        ] {
            let words = identifier_words(name);
            assert!(!words.iter().any(String::is_empty), "{name} -> {words:?}");
            assert_eq!(words, ["parse", "token"], "{name}");
        }
    }

    // ── Which kind wins ─────────────────────────────────────────────────────

    #[test]
    fn an_http_route_outranks_every_other_kind() {
        // A name matching two vocabularies must resolve the same way every
        // time, and the most specific claim is the one that carries the
        // attacker's request. Order here is the whole of the "most specific
        // kind" promise in the doc comment.
        assert_eq!(
            classify_entry_point(&ent("parse_handler", "m::parse_handler")),
            Some(EntryPointKind::HttpRoute)
        );
        // A route decorator in the source outranks a parser NAME too.
        let mut decorated =
            ent_with_source("parse_config", "@app.route('/x')\ndef parse_config():");
        decorated.file_path = "src/api.py".into();
        assert_eq!(
            classify_entry_point(&decorated),
            Some(EntryPointKind::HttpRoute)
        );
    }

    #[test]
    fn a_parser_outranks_the_cli_and_event_vocabularies() {
        assert_eq!(
            classify_entry_point(&ent("load_listener", "m::load_listener")),
            Some(EntryPointKind::Parser)
        );
    }

    // ── HTTP route names ────────────────────────────────────────────────────

    #[test]
    fn a_route_word_counts_at_the_head_or_the_tail_but_not_alone() {
        // Head and tail are two separate lists in the code, so each needs its
        // own case. And a bare `handler` is one word: with nothing to qualify
        // it, matching it would sweep in every callback in the tree.
        assert_eq!(
            classify_entry_point(&ent("handle_login", "m::handle_login")),
            Some(EntryPointKind::HttpRoute)
        );
        assert_eq!(
            classify_entry_point(&ent("loginHandler", "m::loginHandler")),
            Some(EntryPointKind::HttpRoute)
        );
        for lone in ["handler", "route", "endpoint", "view", "controller"] {
            assert_eq!(
                classify_entry_point(&ent(lone, &format!("m::{lone}"))),
                None,
                "the single word {lone} was treated as a route"
            );
        }
    }

    #[test]
    fn a_route_word_in_the_middle_is_not_a_route() {
        // Only the first and last words are consulted. `get_route_table` reads
        // routes, it does not serve one.
        assert_eq!(
            classify_entry_point(&ent("get_route_table", "m::get_route_table")),
            None
        );
    }

    // ── Route evidence in the source snippet ────────────────────────────────

    #[test]
    fn ordinary_source_is_not_mistaken_for_a_route() {
        // The counterpart of the decorator test: with no framework marker at
        // all, the snippet must decide nothing. Without this, "everything is a
        // route" would pass every other test in this file.
        let plain = ent_with_source(
            "compute_total",
            "def compute_total(items):\n    return sum(items)",
        );
        assert_eq!(classify_entry_point(&plain), None);
        // A mention of the word route in prose is not a registration either.
        let prose = ent_with_source("compute_total", "# pick the shortest route home\nreturn 1");
        assert_eq!(classify_entry_point(&prose), None);
    }

    #[test]
    fn route_markers_are_recognised_whatever_their_case() {
        // The snippet is lowercased before matching, so a Rust `#[Get(...)]`
        // or a decorator written in mixed case still counts.
        for snippet in ["@App.Route('/x')", "#[GET(\"/x\")]", "Router.Get('/x', h)"] {
            let e = ent_with_source("f", snippet);
            assert_eq!(
                classify_entry_point(&e),
                Some(EntryPointKind::HttpRoute),
                "{snippet} was not recognised"
            );
        }
    }

    #[test]
    fn a_framework_marker_from_each_supported_family_is_recognised() {
        // Eighteen patterns in one boolean chain; a family dropped from it
        // silently stops seeding taint for every project using that framework.
        for snippet in [
            "@app.route('/')",
            "@bp.route('/')",
            "@router.get('/')",
            "@get('/')",
            "@post('/')",
            "@put('/')",
            "@delete('/')",
            "@patch('/')",
            "#[get(\"/\")]",
            "#[post(\"/\")]",
            "#[put(\"/\")]",
            "#[delete(\"/\")]",
            "#[patch(\"/\")]",
            "app.get('/', h)",
            "app.post('/', h)",
            "router.get('/', h)",
            "router.post('/', h)",
            "fastify.get('/', h)",
            "fastify.post('/', h)",
        ] {
            assert_eq!(
                classify_entry_point(&ent_with_source("f", snippet)),
                Some(EntryPointKind::HttpRoute),
                "{snippet} was not recognised as a route registration"
            );
        }
    }

    // ── Parser names ────────────────────────────────────────────────────────

    #[test]
    fn only_a_leading_ingest_verb_makes_a_multi_word_parser() {
        // The verb has to be what the function DOES, not a word it happens to
        // contain. `token_parse_helper` is not an ingest point.
        assert_eq!(
            classify_entry_point(&ent("decode_payload", "m::decode_payload")),
            Some(EntryPointKind::Parser)
        );
        assert_eq!(
            classify_entry_point(&ent("token_parse_helper", "m::token_parse_helper")),
            None
        );
    }

    #[test]
    fn the_exact_ingest_verbs_are_entry_points_on_their_own() {
        for verb in [
            "parse",
            "load",
            "loads",
            "decode",
            "deserialize",
            "tokenize",
            "lex",
            "compile",
            "unmarshal",
            "unflatten",
        ] {
            assert_eq!(
                classify_entry_point(&ent(verb, &format!("m::{verb}"))),
                Some(EntryPointKind::Parser),
                "{verb} is in EXACT but did not classify"
            );
        }
    }

    #[test]
    fn a_serializer_is_never_an_entry_point() {
        // Documented and deliberate: these EMIT, they do not read external
        // input. Their inverses do, and are kept. Blurring the two seeds taint
        // from every output path in the tree.
        for out in ["dump", "dumps", "encode", "serialize", "marshal", "flatten"] {
            assert_eq!(
                classify_entry_point(&ent(out, &format!("m::{out}"))),
                None,
                "the output verb {out} seeded reachability"
            );
        }
        for inverse in ["decode", "deserialize", "unmarshal", "unflatten"] {
            assert_eq!(
                classify_entry_point(&ent(inverse, &format!("m::{inverse}"))),
                Some(EntryPointKind::Parser),
                "the ingest verb {inverse} stopped classifying"
            );
        }
    }

    // ── CLI and event handlers ──────────────────────────────────────────────

    #[test]
    fn the_cli_names_are_matched_whole_and_case_insensitively() {
        for name in ["main", "Main", "MAIN", "cli", "run_cli", "run_main"] {
            assert_eq!(
                classify_entry_point(&ent(name, &format!("m::{name}"))),
                Some(EntryPointKind::Cli),
                "{name} did not classify as a CLI entry point"
            );
        }
        // Whole-name only: `mainloop` runs a loop, it is not the process entry.
        for near in ["mainloop", "domain", "remain"] {
            assert_eq!(
                classify_entry_point(&ent(near, &format!("m::{near}"))),
                None,
                "{near}"
            );
        }
    }

    #[test]
    fn an_on_prefix_needs_something_to_follow_it() {
        assert_eq!(
            classify_entry_point(&ent("on_message", "m::on_message")),
            Some(EntryPointKind::EventHandler)
        );
        assert_eq!(
            classify_entry_point(&ent("onMessage", "m::onMessage")),
            Some(EntryPointKind::EventHandler)
        );
        // `on` alone, and words merely starting with those letters.
        assert_eq!(classify_entry_point(&ent("on", "m::on")), None);
        assert_eq!(classify_entry_point(&ent("online", "m::online")), None);
    }

    #[test]
    fn handle_event_is_a_handler_and_handle_anything_else_is_a_route() {
        // Both vocabularies claim `handle`, and the module promises the "most
        // specific kind" wins. `handle event …` is the two-word shape, so it
        // outranks the one-word head match — which the ordering used to get
        // backwards, leaving the event branch unreachable.
        for name in ["handle_event_batch", "handleEventBatch", "handle_event"] {
            assert_eq!(
                classify_entry_point(&ent(name, &format!("m::{name}"))),
                Some(EntryPointKind::EventHandler),
                "{name} should be the more specific kind"
            );
        }
        // Anything else led by `handle` stays a route.
        for name in ["handle_login", "handleRequest"] {
            assert_eq!(
                classify_entry_point(&ent(name, &format!("m::{name}"))),
                Some(EntryPointKind::HttpRoute),
                "{name}"
            );
        }
    }

    #[test]
    fn the_reported_kind_never_changes_what_is_reachable() {
        // The kinds label an entry point; they do not rank it. Every kind seeds
        // the walk equally, so re-ordering the classifier — as the fix above
        // does — must leave the taint cone identical.
        let mut entities = vec![
            ent("handle_event_batch", "m::handle_event_batch"),
            ent("helper", "m::helper"),
        ];
        classify_entry_points(&mut entities);
        assert_eq!(entities[0].entry_point, Some(EntryPointKind::EventHandler));
        let reachable =
            compute_reachability(&entities, &[edge("m::handle_event_batch", "m::helper")]);
        assert!(reachable.contains("m::handle_event_batch") && reachable.contains("m::helper"));
    }

    // ── Which files may seed taint ──────────────────────────────────────────

    #[test]
    fn a_production_path_still_seeds() {
        // The control for every non-production test here. If the path check
        // rejected everything, the reachable set would always be empty and no
        // rule gated on it would ever fire.
        let mut e = ent_in("parse", "src/sqlparse/sql.py");
        classify_entry_points(std::slice::from_mut(&mut e));
        assert_eq!(e.entry_point, Some(EntryPointKind::Parser));
    }

    #[test]
    fn a_test_directory_at_the_top_level_counts_as_one() {
        // A ROOT-RELATIVE path, which is what `classify_entry_points_under_root`
        // now hands the classifier after stripping the analysis root — and what
        // `walk_source_files` produces before the analyzer joins it back to
        // absolute.
        for path in [
            "tests/helpers.py",
            "test/x.js",
            "spec/foo.rb",
            "specs/foo.rb",
            "__tests__/x.js",
            "__mocks__/x.js",
            "fixtures/data.py",
            "test-utils/x.js",
            "testing/util.go",
            "examples/app.py",
            "example/app.py",
            "tutorial/demo.py",
            "tutorials/demo.py",
        ] {
            let mut e = ent_in("parse", path);
            classify_entry_points(std::slice::from_mut(&mut e));
            assert_eq!(
                e.entry_point, None,
                "{path} was allowed to seed reachability"
            );
        }
    }

    #[test]
    fn every_non_production_shape_is_recognised() {
        // Each is a separate arm of one boolean expression, and each was added
        // because a real corpus tripped over it.
        for path in [
            "src/app.test.js",
            "src/app.spec.ts",
            "src/test/x.py",
            "src/tests/x.py",
            "src/spec/x.rb",
            "src/specs/x.rb",
            "src/__tests__/x.js",
            "src/__mocks__/x.js",
            "src/fixtures/x.py",
            "src/test-utils/x.js",
            "src/testing/x.py",
            "src/examples/x.py",
            "src/example/x.py",
            "src/tutorial/x.py",
            "src/tutorials/x.py",
            "core/benches/peak_rss.rs",
            "src/bench/x.go",
            "fuzz/fuzz_targets/parse.rs",
            "conftest.py",
            "pkg/conftest.py",
            "pkg/api_test.go",
            "pkg/test_api.py",
            "pkg/api_test.py",
        ] {
            let mut e = ent_in("parse", path);
            classify_entry_points(std::slice::from_mut(&mut e));
            assert_eq!(
                e.entry_point, None,
                "{path} was allowed to seed reachability"
            );
        }
    }

    #[test]
    fn a_windows_path_is_normalised_before_it_is_judged() {
        // The separator is replaced before matching; without that, every
        // Windows checkout seeds taint from its own test suite.
        let mut e = ent_in("parse", r"src\tests\helpers.py");
        classify_entry_points(std::slice::from_mut(&mut e));
        assert_eq!(e.entry_point, None);
    }

    #[test]
    fn a_production_name_that_merely_resembles_a_test_still_seeds() {
        // `contest.py`, `latest.py`, `protest/` are production files. Matching
        // them would quietly blind the analysis to real entry points.
        for path in ["src/contest.py", "src/latest.py", "src/protests/api.py"] {
            let mut e = ent_in("parse", path);
            classify_entry_points(std::slice::from_mut(&mut e));
            assert_eq!(
                e.entry_point,
                Some(EntryPointKind::Parser),
                "{path} was wrongly cleared"
            );
        }
    }

    #[test]
    fn an_inline_rust_test_is_cleared_even_in_a_production_file() {
        // `#[cfg(test)] mod tests` lives inside `src/*.rs`, where the path
        // check cannot see it. The extractor marks it; this must honour the
        // mark, including for entities the extractor PRECLASSIFIED as routes.
        let mut e = ent_in("parse_fixture", "src/api.rs");
        e.metadata
            .insert("test_context".to_string(), serde_json::Value::Bool(true));
        e.entry_point = Some(EntryPointKind::HttpRoute); // preclassified by the extractor
        classify_entry_points(std::slice::from_mut(&mut e));
        assert_eq!(
            e.entry_point, None,
            "an inline test kept its entry-point marker"
        );
    }

    #[test]
    fn a_preclassified_production_entity_keeps_its_kind() {
        // The extractors classify Rust route attributes and JS route
        // registrations themselves. Re-running the name classifier over them
        // would downgrade a known route to whatever its name suggests.
        let mut e = ent_in("index", "src/api.rs");
        e.entry_point = Some(EntryPointKind::HttpRoute);
        classify_entry_points(std::slice::from_mut(&mut e));
        assert_eq!(e.entry_point, Some(EntryPointKind::HttpRoute));
    }

    // ── The walk itself ─────────────────────────────────────────────────────

    #[test]
    fn only_entities_reachable_from_an_entry_point_are_in_the_cone() {
        // The negative half of the transitive test: something the entry point
        // cannot reach must stay out. A BFS that returned every entity would
        // pass "covers transitive callees" and destroy the precision the whole
        // module exists for.
        let mut entities = vec![
            ent("parse", "m::parse"),
            ent("helper", "m::helper"),
            ent("orphan", "m::orphan"),
        ];
        classify_entry_points(&mut entities);
        let reachable = compute_reachability(&entities, &[edge("m::parse", "m::helper")]);
        assert!(reachable.contains("m::parse") && reachable.contains("m::helper"));
        assert!(
            !reachable.contains("m::orphan"),
            "an unreachable entity entered the cone: {reachable:?}"
        );
    }

    #[test]
    fn the_walk_follows_edges_forwards_only() {
        // Callers of an entry point are not themselves reachable FROM it.
        // Reversing the direction inverts the meaning of the whole projection.
        let mut entities = vec![ent("parse", "m::parse"), ent("caller", "m::caller")];
        classify_entry_points(&mut entities);
        let reachable = compute_reachability(&entities, &[edge("m::caller", "m::parse")]);
        assert!(reachable.contains("m::parse"));
        assert!(
            !reachable.contains("m::caller"),
            "the walk ran backwards: {reachable:?}"
        );
    }

    #[test]
    fn an_empty_entity_list_yields_an_empty_cone() {
        assert!(compute_reachability(&[], &[edge("a", "b")]).is_empty());
    }

    #[test]
    fn parse_name_classified_as_parser() {
        let e = ent("parse", "sqlparse/sql.py::parse");
        assert_eq!(classify_entry_point(&e), Some(EntryPointKind::Parser));
    }

    #[test]
    fn parser_class_name_not_classified_as_parser() {
        // `parser` is a common class name, not a parse entry point. Removing
        // the bare `parse` prefix from PREFIXES (it's already in EXACT) means
        // `parser` must NOT be classified as a parser entry point.
        assert_eq!(
            classify_entry_point(&ent("parser", "m::Parser")),
            None,
            "the class name 'parser' must not be classified as a parser entry point",
        );
        // The exact verb and the underscore-anchored prefix still classify.
        assert_eq!(
            classify_entry_point(&ent("parse", "m::parse")),
            Some(EntryPointKind::Parser),
        );
        assert_eq!(
            classify_entry_point(&ent("parse_token", "m::parse_token")),
            Some(EntryPointKind::Parser),
        );
    }

    #[test]
    fn camelcase_entry_points_classify_like_snake_case() {
        use EntryPointKind::*;
        let c = |n: &str| classify_entry_point(&ent(n, &format!("m::{n}")));
        // Parser verbs — camelCase now matches, exactly like snake_case.
        assert_eq!(c("parseRequest"), Some(Parser));
        assert_eq!(c("decodeToken"), Some(Parser));
        assert_eq!(c("deserializePayload"), Some(Parser));
        assert_eq!(c("parse_token"), Some(Parser)); // snake_case unchanged
                                                    // Single-word class-ish names must NOT classify (recall must not
                                                    // become over-seeding).
        assert_eq!(c("parser"), None);
        assert_eq!(c("loader"), None);
        assert_eq!(c("decoder"), None);
        // HTTP handlers — camelCase head and tail.
        assert_eq!(c("handleRequest"), Some(HttpRoute));
        assert_eq!(c("getUserHandler"), Some(HttpRoute));
        assert_eq!(c("userController"), Some(HttpRoute));
        assert_eq!(c("handle_request"), Some(HttpRoute)); // snake unchanged
                                                          // Event handlers — camelCase.
        assert_eq!(c("onMessage"), Some(EventHandler));
        assert_eq!(c("kafkaConsumer"), Some(EventHandler));
        assert_eq!(c("on_message"), Some(EventHandler)); // snake unchanged
                                                         // Single-word false-positive guards preserved.
        assert_eq!(c("iceconsumer"), None);
        assert_eq!(c("online"), None);
        assert_eq!(c("once"), None);
    }

    #[test]
    fn python_underscore_test_suffix_is_non_production() {
        // pytest collects both conventions; both must be cleared.
        assert!(is_non_production_path("pkg/api_test.py"));
        assert!(is_non_production_path("pkg/test_api.py"));
        assert!(is_non_production_path("pkg/api_test.go"));
        assert!(is_non_production_path("conftest.py"));
        assert!(is_non_production_path("sub/conftest.py"));
        // Production files that merely contain the substrings must NOT match.
        assert!(!is_non_production_path("src/attestation.py"));
        assert!(!is_non_production_path("src/latest.py"));
        assert!(!is_non_production_path("src/contest.go"));
        assert!(!is_non_production_path("src/api.py"));
    }

    #[test]
    fn output_and_transform_verbs_are_not_parser_entry_points() {
        // Output-only serializers and non-ingesting transforms do NOT read
        // external input, so they must not seed reachability. `flatten`
        // (e.g. sqlparse TokenList::flatten — a tree walk) is a transform,
        // not an ingress: a recursion-guard RULE may still target it by name
        // elsewhere, but it is not an ENTRY POINT here.
        for name in ["dump", "dumps", "encode", "serialize", "marshal", "flatten"] {
            assert_eq!(
                classify_entry_point(&ent(name, &format!("m::{name}"))),
                None,
                "{name} is output/transform-only and must not be an entry point",
            );
        }
        // The INGESTING inverses are still entry points.
        for name in ["decode", "deserialize", "unmarshal", "unflatten"] {
            assert_eq!(
                classify_entry_point(&ent(name, &format!("m::{name}"))),
                Some(EntryPointKind::Parser),
                "{name} ingests external input and must remain an entry point",
            );
        }
    }

    #[test]
    fn internal_helper_not_classified() {
        assert_eq!(
            classify_entry_point(&ent("register", "flask/blueprints::register")),
            None
        );
        assert_eq!(
            classify_entry_point(&ent("extend", "flask/blueprints::extend")),
            None
        );
        assert_eq!(
            classify_entry_point(&ent("list_templates", "flask/templating::list_templates")),
            None
        );
    }

    #[test]
    fn generic_verbs_no_longer_seed_as_parser() {
        // These over-matched ordinary code and were removed from the parser
        // vocabulary; they must not classify as entry points by name alone.
        for n in [
            "render",
            "visit",
            "walk",
            "traverse",
            "transform",
            "evaluate",
            "interpret",
        ] {
            assert_eq!(
                classify_entry_point(&ent(n, &format!("m::{n}"))),
                None,
                "generic verb '{n}' must not seed reachability as a parser",
            );
        }
    }

    #[test]
    fn event_handler_requires_word_boundary() {
        // Word-boundary names match...
        assert_eq!(
            classify_entry_point(&ent("kafka_consumer", "m::kafka_consumer")),
            Some(EntryPointKind::EventHandler),
        );
        assert_eq!(
            classify_entry_point(&ent("consumer", "m::consumer")),
            Some(EntryPointKind::EventHandler),
        );
        // ...but a bare substring at no boundary must not.
        assert_eq!(
            classify_entry_point(&ent("iceconsumer", "m::iceconsumer")),
            None
        );
        assert_eq!(
            classify_entry_point(&ent("prelistener_cache", "m::prelistener_cache")),
            None
        );
    }

    #[test]
    fn main_classified_as_cli() {
        assert_eq!(
            classify_entry_point(&ent("main", "app::main")),
            Some(EntryPointKind::Cli)
        );
    }

    #[test]
    fn http_decorator_in_source_classified_as_route() {
        let mut e = ent("login", "app::login");
        e.source_snippet = Some("@app.route('/login', methods=['POST'])\ndef login():".into());
        assert_eq!(classify_entry_point(&e), Some(EntryPointKind::HttpRoute));
    }

    #[test]
    fn reachability_covers_transitive_callees() {
        let mut entities = vec![
            ent("parse", "m::parse"),
            ent("helper", "m::helper"),
            ent("leaf", "m::leaf"),
            ent("orphan", "m::orphan"),
        ];
        classify_entry_points(&mut entities);
        let edges = vec![edge("m::parse", "m::helper"), edge("m::helper", "m::leaf")];
        let reachable = compute_reachability(&entities, &edges);
        assert!(reachable.contains("m::parse"));
        assert!(reachable.contains("m::helper"));
        assert!(reachable.contains("m::leaf"));
        assert!(!reachable.contains("m::orphan"));
    }

    #[test]
    fn test_file_route_not_classified_as_entry() {
        // Flask has @app.route in its own tests/ — those are test
        // fixtures, not real inputs; they must not seed reachability.
        let mut entities = vec![Entity {
            name: "login".to_string(),
            qualified_name: "tests/test_auth.py::login".to_string(),
            entity_type: EntityKind::Function,
            file_path: "tests/test_auth.py".to_string(),
            line_number: 1,
            end_line: None,
            source_snippet: Some("@app.route('/login')\ndef login():".into()),
            content_digest: None,
            visibility: Default::default(),
            documented: None,
            non_production: None,
            metadata: Default::default(),
            body_features: None,
            entry_point: None,
            parameters: Vec::new(),
            returns_args: Vec::new(),
        }];
        classify_entry_points(&mut entities);
        assert_eq!(entities[0].entry_point, None);
    }

    #[test]
    fn examples_folder_not_seeded() {
        // Absolute paths match real-world Muundo output; the filter
        // uses substring `.contains("/examples/")` with leading slash.
        let mut entities = vec![Entity {
            name: "main".to_string(),
            qualified_name: "/repo/examples/tutorial/app.py::main".to_string(),
            entity_type: EntityKind::Function,
            file_path: "/repo/examples/tutorial/app.py".to_string(),
            line_number: 1,
            end_line: None,
            source_snippet: None,
            content_digest: None,
            visibility: Default::default(),
            documented: None,
            non_production: None,
            metadata: Default::default(),
            body_features: None,
            entry_point: None,
            parameters: Vec::new(),
            returns_args: Vec::new(),
        }];
        classify_entry_points(&mut entities);
        assert_eq!(entities[0].entry_point, None);
    }

    #[test]
    fn reachability_without_entry_points_is_empty() {
        let entities = vec![ent("register", "m::register"), ent("extend", "m::extend")];
        let edges = vec![edge("m::register", "m::extend")];
        let reachable = compute_reachability(&entities, &edges);
        assert!(reachable.is_empty());
    }

    #[test]
    fn reachability_projection_excludes_unresolved_external_callees() {
        let mut entry = ent("handler", "app.py::handler");
        entry.entry_point = Some(EntryPointKind::HttpRoute);
        let local = ent("helper", "app.py::helper");
        let entities = vec![entry, local];
        let edges = vec![
            edge("app.py::handler", "app.py::helper"), // resolved local entity
            edge("app.py::handler", "os.system"),      // unresolved external callee
        ];
        let reachable = compute_reachability(&entities, &edges);
        assert!(
            reachable.contains("app.py::handler"),
            "the entry itself is reachable"
        );
        assert!(
            reachable.contains("app.py::helper"),
            "the local entity is reachable"
        );
        assert!(
            !reachable.contains("os.system"),
            "an unresolved external callee must NOT appear in the entity-reachability projection",
        );
    }

    #[test]
    fn reachability_handles_cycles() {
        let mut entities = vec![ent("parse", "m::parse"), ent("a", "m::a"), ent("b", "m::b")];
        classify_entry_points(&mut entities);
        let edges = vec![
            edge("m::parse", "m::a"),
            edge("m::a", "m::b"),
            edge("m::b", "m::a"),
        ];
        let reachable = compute_reachability(&entities, &edges);
        assert_eq!(reachable.len(), 3);
    }
    /// The receiver of a route decorator is the one part a developer names
    /// freely, and it used to be the part the rule matched on. A FastAPI
    /// service written `api = FastAPI()` produced NO entry point and an EMPTY
    /// reachable set — a report saying the whole project was dead code.
    #[test]
    fn a_route_decorator_is_recognised_whatever_the_app_is_called() {
        for receiver in ["app", "api", "bp", "router", "v1", "service", "my_app"] {
            for verb in [
                "route",
                "get",
                "post",
                "put",
                "delete",
                "patch",
                "websocket",
            ] {
                let src = format!("@{receiver}.{verb}(\"/x\")\ndef handler():");
                let mut e = ent_with_source("handler", &src);
                classify_entry_points(std::slice::from_mut(&mut e));
                assert_eq!(
                    e.entry_point,
                    Some(EntryPointKind::HttpRoute),
                    "@{receiver}.{verb} must be a route",
                );
            }
        }
    }

    /// `@mock.patch` is the one common decorator that collides with an HTTP
    /// verb. Marking every mocked function an entry point would seed taint
    /// through half a test suite.
    #[test]
    fn a_mock_patch_decorator_is_not_a_route() {
        for src in [
            "@mock.patch(\"pkg.thing\")\ndef test_it():",
            "@unittest.mock.patch(\"pkg.thing\")\ndef test_it():",
        ] {
            let mut e = ent_with_source("do_work", src);
            classify_entry_points(std::slice::from_mut(&mut e));
            assert_ne!(
                e.entry_point,
                Some(EntryPointKind::HttpRoute),
                "mock.patch must not be a route: {src}",
            );
        }
        // Nor a decorator with no call, nor one with no receiver.
        for src in ["@dataclass\ndef f():", "@app.route\ndef f():"] {
            let mut e = ent_with_source("do_work", src);
            classify_entry_points(std::slice::from_mut(&mut e));
            assert_ne!(e.entry_point, Some(EntryPointKind::HttpRoute), "{src}");
        }
    }
}
