//! Which of several declarations sharing one qualified name a call reaches.
//!
//! `JsonConvert::SerializeObject` is eight declarations, and the qualified
//! name a call resolves to is all eight. The oracle-measured gap this leaves
//! is the largest single one in the engine: 2 577 of gson's 3 015 misses and
//! 5 077 of Newtonsoft.Json's 6 371 are calls placed on the right method
//! whose overload is unnamed.
//!
//! The entity identity is not changed — `qualified_name` stays what every
//! consumer keys on. The edge gains `declaration_line`, the line of the one
//! overload the call fits, decided from what the call PASSES and what each
//! declaration ACCEPTS: first the count, then the types the source writes
//! for the arguments against the types written for the parameters. Nothing
//! is inferred: a literal has a type, a construction names one, a plain name
//! has the type its declaration wrote, and anything else refuses no
//! candidate. Where more than one candidate survives, the field stays
//! absent and the set stands.

use crate::models::{CallEdge, CallResolution, Entity, EntityKind};
use crate::parser::{ArgumentShape, Arity, ParsedFile};
use std::collections::{HashMap, HashSet};

/// The facts of one file the choice reads.
struct FileFacts<'a> {
    arities: &'a [(u32, String, Arity)],
    types: &'a [(u32, String, Vec<String>)],
    counts: &'a [(u32, String, usize)],
    shapes: &'a [(u32, String, Vec<ArgumentShape>)],
    typed_names: &'a [(u32, u32, String, String)],
    returns: &'a [(u32, String, String)],
    type_arguments: &'a [(u32, String, usize)],
    type_parameters: &'a [(u32, String, usize)],
    uninferable: &'a [(u32, String, bool)],
    call_bound: &'a [(u32, u32, String, u32, String)],
    language: crate::parser::Language,
}

/// What the whole tree says, read once for every edge.
struct Tree<'a> {
    facts: HashMap<&'a str, FileFacts<'a>>,
    /// The bare names of the types this tree declares.
    declared: HashSet<&'a str>,
    /// Those among them that are CLASSES, not interfaces: a lambda fits none.
    concrete: HashSet<&'a str>,
    /// Each declared type's written bases — `extends` and `implements` —
    /// by bare name.
    bases: &'a HashMap<String, Vec<String>>,
    /// The one in-tree declaration each call site reached: `(file, line,
    /// name) -> qualified name`, absent where a line calls a name twice.
    reached: HashMap<(String, u32, String), Option<String>>,
    /// Every entity by qualified name, first declaration wins.
    by_qn: HashMap<&'a str, &'a Entity>,
    /// Every declaration under each qualified name: the overloads.
    overloads: HashMap<&'a str, Vec<&'a Entity>>,
    /// `(type, field) -> the field's written type`, from every file.
    fields: HashMap<(&'a str, &'a str), &'a str>,
    /// `(class, member) -> what each declaration inside a C++ class body
    /// accepts`: the defaults a member defined in the `.cc` does not repeat.
    declared_in_the_class: HashMap<(&'a str, &'a str), Vec<Arity>>,
    /// The enum each variant of the tree belongs to, where one alone declares
    /// it: `XML_SUCCESS` is an `XMLError`.
    enum_of_variant: HashMap<&'a str, &'a str>,
    /// Every C++ method of the tree by bare name: what a call written as a
    /// receiver — `doc.RootElement()->…` — may have reached.
    cpp_methods_by_name: HashMap<&'a str, Vec<&'a Entity>>,
}

/// Set `declaration_line` on every in-tree edge whose callee is an overload
/// set the call's arguments fit exactly one member of.
///
/// `bases` is the tree's written hierarchy, bare subclass name to bare base
/// names, from the `Extends` and `Implements` dependencies.
pub(crate) fn name_the_overload(
    edges: &mut [CallEdge],
    entities: &[Entity],
    files: &[ParsedFile],
    bases: &HashMap<String, Vec<String>>,
    left_out: &HashSet<(&str, u32)>,
) {
    let (by_qn_all, by_owner_name) = index_members(entities);
    let tree = Tree {
        facts: files
            .iter()
            .map(|pf| (pf.file_path.as_str(), facts_of(pf)))
            .collect(),
        declared: entities
            .iter()
            .filter(|e| names_a_type(e))
            .map(|e| e.name.as_str())
            .collect(),
        concrete: entities
            .iter()
            .filter(|e| {
                matches!(
                    e.entity_type,
                    EntityKind::Class | EntityKind::Struct | EntityKind::Enum
                )
            })
            .map(|e| e.name.as_str())
            .collect(),
        bases,
        reached: what_each_site_reached(edges),
        by_qn: entities
            .iter()
            .map(|e| (e.qualified_name.as_str(), e))
            .collect(),
        overloads: by_qn_all.clone(),
        fields: fields_agreed(files),
        declared_in_the_class: index_class_declarations(entities, files),
        enum_of_variant: index_enum_variants(entities),
        cpp_methods_by_name: entities
            .iter()
            .filter(|e| e.entity_type == crate::models::EntityKind::Method)
            .filter(|e| CPP_EXTENSIONS.iter().any(|x| e.file_path.ends_with(x)))
            .fold(
                HashMap::new(),
                |mut by_name: HashMap<&str, Vec<&Entity>>, e| {
                    by_name.entry(e.name.as_str()).or_default().push(e);
                    by_name
                },
            ),
    };
    let shapes = CSharpShapes {
        twins: index_twin_types(entities),
        partial: partial_types(entities),
        sources: files
            .iter()
            .filter(|pf| {
                matches!(
                    pf.language,
                    crate::parser::Language::CSharp | crate::parser::Language::Cpp
                )
            })
            .map(|pf| (pf.file_path.as_str(), pf.source_text.as_str()))
            .collect(),
    };
    for edge in edges.iter_mut() {
        // A LINE THE RESOLVER ALREADY DECIDED stands: an extension told by its
        // receiver, a class told from the factory that shares its name.
        if edge.resolution != Some(CallResolution::InTree) || edge.declaration_line.is_some() {
            continue;
        }
        let Some(own) = by_qn_all.get(edge.callee.as_str()) else {
            continue;
        };
        // WHAT THE BUILD LEAVES OUT IS NO CANDIDATE: of `print` under
        // `#[cfg(feature = "color")]` and under its `not`, the crate's
        // default features keep one.
        let built: Vec<&Entity> = own
            .iter()
            .copied()
            .filter(|e| !left_out.contains(&(e.file_path.as_str(), e.line_number)))
            .collect();
        let narrowed = !built.is_empty() && built.len() < own.len();
        if let ([only], true) = (built.as_slice(), narrowed) {
            edge.declaration_line = Some(only.line_number);
            continue;
        }
        let own = if narrowed { &built } else { own };
        name_one(edge, own, &by_owner_name, &tree, &shapes);
    }
}

/// The qualified names of the C# types declared `partial`.
fn partial_types(entities: &[Entity]) -> HashSet<&str> {
    entities
        .iter()
        .filter(|e| e.file_path.ends_with(".cs") && names_a_type(e))
        .filter(|e| {
            e.source_snippet.as_deref().is_some_and(|snippet| {
                let head = snippet.split('{').next().unwrap_or(snippet);
                head.split_whitespace().any(|word| word == "partial")
            })
        })
        .map(|e| e.qualified_name.as_str())
        .collect()
}

/// What the C# rules read beside the tree: twin types, partial types and
/// the sources a call's written receiver is read from.
struct CSharpShapes<'a> {
    twins: TwinTypes<'a>,
    partial: HashSet<&'a str>,
    sources: HashMap<&'a str, &'a str>,
}

/// Name the one overload of `own` an in-tree edge calls, where one is named.
fn name_one(
    edge: &mut CallEdge,
    own: &[&Entity],
    by_owner_name: &HashMap<(&str, &str), Vec<&Entity>>,
    tree: &Tree,
    shapes: &CSharpShapes,
) {
    let halves = every_half(edge, own, by_owner_name, &shapes.partial);
    let own = halves.as_deref().unwrap_or(own);
    let as_written = written_at(&shapes.sources, edge);
    let twin =
        the_twin_the_receiver_names(edge, &shapes.sources, as_written, own, &shapes.twins, tree);
    if let Some([only]) = twin.as_deref() {
        edge.declaration_line = Some(only.line_number);
        return;
    }
    let own = twin.as_deref().unwrap_or(own);
    if let Some(chosen) = the_const_one_or_not(edge, own, &shapes.sources, tree) {
        edge.declaration_line = Some(chosen.line_number);
        edge.callee = chosen.qualified_name.clone();
        return;
    }
    // AN INTERFACE IS NEVER CALLED: `XYZColorSpace(whitePoint)` beside
    // `interface XYZColorSpace` is the factory function of that name.
    if let Some(only) = the_one_that_is_not_an_interface(own)
        .or_else(|| the_one_not_deleted(own))
        .or_else(|| the_move_or_the_copy(edge, own, &shapes.sources))
        .or_else(|| the_nearest_one_written_before(edge, own, tree))
    {
        edge.declaration_line = Some(only.line_number);
        return;
    }
    let winner = the_implementation_behind_its_overloads(own)
        .or_else(|| the_one_among(edge, own, by_owner_name, tree));
    // ONE HALF STOOD FOR THE PARTIAL TYPE, and no overload of any half is
    // the one: the half the resolver kept is no answer.
    let Some(winner) = winner else {
        if halves.is_some() {
            edge.resolution = Some(CallResolution::Undetermined);
        }
        return;
    };
    edge.declaration_line = Some(winner.line_number);
    // THE BASE CLASS'S OVERLOAD, where it is the one that fits:
    // `writer.WriteValue((char?)null)` on a `JsonTextWriter` reaches the
    // `WriteValue(char?)` its base declares, not the `WriteValue(object)` it
    // overrides.
    if winner.qualified_name != edge.callee {
        edge.callee = winner.qualified_name.clone();
    }
}

/// A C# type declared under one qualified name with different numbers of
/// type parameters — `ScriptVisitor` and `ScriptVisitor<TResult>` — by
/// type name: each declaration's file, line span and type parameters,
/// partial halves in other files included.
type TwinTypes<'a> = HashMap<&'a str, Vec<(&'a str, u32, u32, usize)>>;

/// Every C# type declared twice or more under one qualified name with
/// different numbers of type parameters, partial halves included.
fn index_twin_types(entities: &[Entity]) -> TwinTypes<'_> {
    let mut by_qn: TwinTypes = HashMap::new();
    for e in entities
        .iter()
        .filter(|e| e.file_path.ends_with(".cs") && names_a_type(e))
    {
        let snippet = e.source_snippet.as_deref().unwrap_or("");
        let parameters = ["class ", "struct ", "interface ", "record "]
            .iter()
            .find_map(|keyword| {
                let (_, rest) = snippet.split_once(&format!("{keyword}{}", e.name))?;
                Some(type_arguments_in(
                    rest.split(['{', '(', ':', '\n']).next().unwrap_or(""),
                ))
            })
            .unwrap_or(0);
        by_qn.entry(e.name.as_str()).or_default().push((
            e.file_path.as_str(),
            e.line_number,
            e.end_line.unwrap_or(e.line_number),
            parameters,
        ));
    }
    by_qn.retain(|_, all| all.iter().any(|(_, _, _, n)| *n != all[0].3));
    by_qn
}

/// How many type arguments a written type starts with: 1 for `<TResult>`
/// and `ScriptVisitor<TResult>`, 2 for `Dictionary<string, List<int>>`.
fn type_arguments_in(written: &str) -> usize {
    let Some((_, inside)) = written.split_once('<') else {
        return 0;
    };
    let mut depth = 0usize;
    let mut count = 1;
    for c in inside.chars() {
        match c {
            '<' => depth += 1,
            '>' if depth == 0 => break,
            '>' => depth -= 1,
            ',' if depth == 0 => count += 1,
            _ => {}
        }
    }
    count
}

/// Every declaration of the called name in every half of the C# `partial`
/// type the callee belongs to, where another half declares one too.
fn every_half<'e>(
    edge: &CallEdge,
    own: &[&'e Entity],
    by_owner_name: &HashMap<(&str, &str), Vec<&'e Entity>>,
    partial: &HashSet<&str>,
) -> Option<Vec<&'e Entity>> {
    let (owner, name) = edge.callee.rsplit_once("::")?;
    if !partial.contains(owner) {
        return None;
    }
    let leaf = owner.rsplit("::").next()?;
    let all: Vec<&Entity> = by_owner_name
        .get(&(leaf, name))?
        .iter()
        .copied()
        .filter(|m| {
            m.qualified_name
                .rsplit_once("::")
                .is_some_and(|(theirs, _)| partial.contains(theirs))
        })
        .collect();
    (all.len() > own.len()).then_some(all)
}

/// What a C# call wrote before its arguments, read from its file at its
/// column: `visitor.Visit` of `visitor.Visit(this)`.
fn written_at<'s>(sources: &HashMap<&str, &'s str>, edge: &CallEdge) -> Option<&'s str> {
    let line = sources
        .get(edge.file_path.as_str())?
        .lines()
        .nth(edge.line_number.checked_sub(1)? as usize)?;
    // The column counts from 1, and points at the name: a receiver written
    // before it, `visitor.`, is read back from the dot.
    let at = edge.column?.checked_sub(1)? as usize;
    let before = line.get(..at)?;
    let start = match before.strip_suffix('.') {
        Some(receiver) => receiver
            .trim_end_matches(|c: char| c.is_alphanumeric() || c == '_')
            .len(),
        None => at,
    };
    let written = line.get(start..)?.split(['(', '<', ' ']).next()?;
    let named = edge.callee.rsplit("::").next()?;
    (written.rsplit('.').next() == Some(named)).then_some(written)
}

/// The type `name` is declared with on a line, arguments included:
/// `ScriptVisitor<TResult>` of `Accept<TResult>(ScriptVisitor<TResult>
/// visitor)` for `ScriptVisitor` and `visitor`.
fn as_declared<'s>(line: &'s str, type_name: &str, name: &str) -> Option<&'s str> {
    line.match_indices(type_name).find_map(|(at, _)| {
        let rest = &line[at + type_name.len()..];
        let mut depth = 0usize;
        let mut end = 0;
        for (i, c) in rest.char_indices() {
            match c {
                '<' => depth += 1,
                '>' if depth > 0 => depth -= 1,
                _ if depth == 0 => break,
                _ => {}
            }
            end = i + c.len_utf8();
        }
        let after = rest[end..]
            .trim_start()
            .trim_start_matches('?')
            .trim_start();
        let named = after
            .strip_prefix(name)
            .is_some_and(|tail| !tail.starts_with(|c: char| c.is_alphanumeric() || c == '_'));
        named.then(|| &line[at..at + type_name.len() + end])
    })
}

/// The members of the twin the receiver is: `visitor.Visit(this)` with
/// `visitor` written `ScriptVisitor<TResult>` keeps the generic twin's
/// `Visit`s; a bare `DefaultVisit(node)` inside one twin keeps its own.
fn the_twin_the_receiver_names<'e>(
    edge: &CallEdge,
    sources: &HashMap<&str, &str>,
    as_written: Option<&str>,
    own: &[&'e Entity],
    twins: &TwinTypes,
    tree: &Tree,
) -> Option<Vec<&'e Entity>> {
    let (class, _) = edge.callee.rsplit_once("::")?;
    let declared = twins.get(class.rsplit("::").next()?)?;
    let parameters_of = |file: &str, line: u32| {
        declared
            .iter()
            .filter(|(f, start, end, _)| *f == file && *start <= line && line <= *end)
            .min_by_key(|(_, start, end, _)| end - start)
            .map(|(_, _, _, n)| *n)
    };
    let receiver = as_written?.rsplit_once('.').map(|(receiver, _)| receiver);
    let wanted = match receiver {
        Some(receiver) => {
            if !receiver.chars().all(|c| c.is_alphanumeric() || c == '_') {
                return None;
            }
            let facts = tree.facts.get(edge.file_path.as_str())?;
            let line = edge.line_number;
            let (from, _, _, written) = facts
                .typed_names
                .iter()
                .filter(|(from, to, bound, _)| bound == receiver && *from <= line && line <= *to)
                .min_by_key(|(from, to, _, _)| to - from)?;
            // THE ROW KEEPS THE TYPE'S NAME ONLY: its arguments are read
            // back from the declaration, `ScriptVisitor<TResult> visitor`.
            let declared = sources
                .get(edge.file_path.as_str())?
                .lines()
                .nth(from.checked_sub(1)? as usize)?;
            as_declared(declared, written, receiver)
                .map(type_arguments_in)
                .unwrap_or_else(|| type_arguments_in(written))
        }
        None => parameters_of(&edge.file_path, edge.line_number)?,
    };
    let kept: Vec<&Entity> = own
        .iter()
        .copied()
        .filter(|m| parameters_of(&m.file_path, m.line_number) == Some(wanted))
        .collect();
    (!kept.is_empty() && kept.len() < own.len()).then_some(kept)
}

/// The one declaration under a name that is not an interface, where the
/// others are.
fn the_one_that_is_not_an_interface<'e>(own: &[&'e Entity]) -> Option<&'e Entity> {
    // Kotlin's interfaces are recorded as classes; the keyword says which.
    let an_interface = |e: &Entity| {
        e.entity_type == EntityKind::Interface
            || e.source_snippet.as_deref().is_some_and(|snippet| {
                let head = snippet.split(['{', '(', ':']).next().unwrap_or(snippet);
                head.split_whitespace().any(|word| word == "interface")
            })
    };
    if own.len() < 2 || !own.iter().any(|e| an_interface(e)) {
        return None;
    }
    let mut callable = own.iter().copied().filter(|e| !an_interface(e));
    let only = callable.next()?;
    callable.next().is_none().then_some(only)
}

/// The JavaScript function a call reaches among several of one name in its
/// own file: the nearest one written above it.
///
/// A test file declares `function makeProgram()` once in each `describe`
/// block, and each block calls its own. The block is the scope, and the
/// declaration above the call in it is the nearest.
fn the_nearest_one_written_before<'e>(
    edge: &CallEdge,
    own: &[&'e Entity],
    tree: &Tree,
) -> Option<&'e Entity> {
    let javascript = tree.facts.get(edge.file_path.as_str()).is_some_and(|f| {
        matches!(
            f.language,
            crate::parser::Language::JavaScript
                | crate::parser::Language::TypeScript
                | crate::parser::Language::Tsx
        )
    });
    let all_here = own
        .iter()
        .all(|e| e.file_path == edge.file_path && e.entity_type == EntityKind::Function);
    if !javascript || !all_here || own.len() < 2 {
        return None;
    }
    own.iter()
        .copied()
        .filter(|e| e.line_number < edge.line_number)
        .max_by_key(|e| e.line_number)
}

/// The one C++ declaration that is not `= delete`.
///
/// `MutexLock(const MutexLock&) = delete;` beside `MutexLock(port::Mutex*)`
/// is a constructor nobody may call: 40 of leveldb's `MutexLock l(&mutex_);`
/// saw two candidates of one argument each and named neither.
fn the_one_not_deleted<'e>(own: &[&'e Entity]) -> Option<&'e Entity> {
    let deleted = |e: &Entity| {
        e.source_snippet
            .as_deref()
            .is_some_and(|text| text.split('{').next().unwrap_or(text).contains("= delete"))
    };
    if own.len() < 2 || !own.iter().any(|e| deleted(e)) {
        return None;
    }
    let mut callable = own.iter().copied().filter(|e| !deleted(e));
    let only = callable.next()?;
    callable.next().is_none().then_some(only)
}

/// C++'s two assignments, told apart by what is assigned.
///
/// `s = db_->Write(…)` assigns a temporary, which `operator=(Status&&)` takes;
/// `s = other` assigns a name, which `operator=(const Status&)` takes. The two
/// parameters spell one type, so nothing else tells them apart — 121 of
/// leveldb's assignments of a `Status`.
fn the_move_or_the_copy<'e>(
    edge: &CallEdge,
    own: &[&'e Entity],
    sources: &HashMap<&str, &str>,
) -> Option<&'e Entity> {
    if !edge.callee.ends_with("::operator=") {
        return None;
    }
    let takes_a_temporary = |e: &&&Entity| {
        e.source_snippet
            .as_deref()
            .is_some_and(|text| text.split('{').next().unwrap_or(text).contains("&&"))
    };
    let (moving, copying): (Vec<&&Entity>, Vec<&&Entity>) = own.iter().partition(takes_a_temporary);
    let ([moving], [copying]) = (moving.as_slice(), copying.as_slice()) else {
        return None;
    };
    let line = sources
        .get(edge.file_path.as_str())?
        .lines()
        .nth(edge.line_number.checked_sub(1)? as usize)?;
    let assigned = line
        .get(edge.column?.checked_sub(1)? as usize..)?
        .split_once('=')?
        .1;
    let assigned = assigned.split(';').next().unwrap_or(assigned);
    Some(if assigned.contains(['(', '{']) {
        moving
    } else {
        copying
    })
}

/// The extensions of the files a C++ method may be declared in.
const CPP_EXTENSIONS: &[&str] = &[
    ".h", ".hh", ".hpp", ".hxx", ".h++", ".ipp", ".inl", ".cc", ".cpp", ".cxx", ".c++",
];

/// Of a C++ method declared twice with the same parameters, once `const`
/// and once not, the one the object it is called on takes.
///
/// `cdoc.FirstChildElement("foo")` with `const XMLDocument& cdoc` is the
/// `const` one, `doc.FirstChildElement()` with `XMLDocument doc` the other;
/// a bare `FirstChild()` or `this->FirstChild()` takes the constness of the
/// method it is written in. A receiver that is itself a call says nothing.
fn the_const_one_or_not<'t>(
    edge: &CallEdge,
    own: &[&Entity],
    sources: &HashMap<&str, &str>,
    tree: &Tree<'t>,
) -> Option<&'t Entity> {
    // A MEMBER DEFINED IN THE `.cpp` is named after that file, its twin
    // defined in the class body after the header: one member either way.
    let without_the_file = |e: &Entity| {
        e.qualified_name
            .split_once("::")
            .map(|(_, rest)| rest.to_string())
    };
    let member = without_the_file(own.first()?)?;
    let twins: Vec<&'t Entity> = tree
        .cpp_methods_by_name
        .get(own.first()?.name.as_str())?
        .iter()
        .copied()
        .filter(|e| without_the_file(e).as_deref() == Some(member.as_str()))
        .collect();
    let (constant, mutable): (Vec<&Entity>, Vec<&Entity>) =
        twins.iter().partition(|e| a_const_method(e));
    let ([constant], [mutable]) = (constant.as_slice(), mutable.as_slice()) else {
        return None;
    };
    let same = own_row_of(tree, constant, |f| f.types) == own_row_of(tree, mutable, |f| f.types);
    if !same || language_of(tree, constant) != Some(crate::parser::Language::Cpp) {
        return None;
    }
    let text = sources.get(edge.file_path.as_str())?;
    let lines: Vec<&str> = text.lines().collect();
    let at = edge.line_number.checked_sub(1)? as usize;
    let before = lines
        .get(at)?
        .get(..edge.column?.checked_sub(1)? as usize)?
        .trim_end();
    // THE CALLER IS THE OVERLOAD WRITTEN AROUND THE CALL: a `const` twin and
    // the other share one qualified name.
    let line = edge.line_number;
    let caller = tree
        .overloads
        .get(edge.caller.as_str())
        .and_then(|all| {
            all.iter().copied().find(|e| {
                e.file_path == edge.file_path
                    && e.line_number <= line
                    && e.end_line.is_none_or(|end| line <= end)
            })
        })
        .or_else(|| tree.by_qn.get(edge.caller.as_str()).copied())?;
    // THE CALLER'S TEXT UP TO THE CALL, where the receiver was declared last.
    let from = (caller.line_number.saturating_sub(1) as usize).min(at);
    let scope = lines[from..at].join("\n") + "\n" + before;
    let on_a_const = const_receiver(
        before,
        &Scope {
            caller,
            text: &scope,
        },
        tree,
        0,
    )?;
    Some(if on_a_const { *constant } else { *mutable })
}

/// Whether the receiver a C++ call is written on, `before` being the text up
/// to its name, is `const`: none or `this` takes the caller's constness, a
/// name its declaration's, and a call — `doc.RootElement()->` — what the
/// method it reaches returns.
fn const_receiver(before: &str, scope: &Scope, tree: &Tree, depth: u8) -> Option<bool> {
    let caller = scope.caller;
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let Some(receiver) = before
        .strip_suffix("->")
        .or_else(|| before.strip_suffix('.'))
    else {
        return Some(a_const_method(caller));
    };
    let receiver = receiver.trim_end();
    if receiver.ends_with(')') {
        return (depth < 4)
            .then(|| what_a_written_call_returns_const(receiver, scope, tree, depth))?;
    }
    let name = &receiver[receiver.trim_end_matches(word).len()..];
    match name {
        "" => None,
        "this" => Some(a_const_method(caller)),
        _ => declared_const_in(scope.text, name),
    }
}

/// A function and its text up to a call in it.
struct Scope<'s> {
    caller: &'s Entity,
    text: &'s str,
}

/// Whether the call that ends `text` returns something `const`: every method
/// of its name agrees, or its `const` twin and the other are told apart by
/// its own receiver.
fn what_a_written_call_returns_const(
    text: &str,
    scope: &Scope,
    tree: &Tree,
    depth: u8,
) -> Option<bool> {
    let open = matching_open_parenthesis(text)?;
    let head = text[..open].trim_end();
    let name = &head[head
        .trim_end_matches(|c: char| c.is_alphanumeric() || c == '_')
        .len()..];
    let methods = tree.cpp_methods_by_name.get(name)?;
    let returns: Vec<bool> = methods
        .iter()
        .filter_map(|m| returns_const(m, name))
        .collect();
    if returns.is_empty() {
        return None;
    }
    if returns.iter().all(|r| *r == returns[0]) {
        return Some(returns[0]);
    }
    let on_a_const = const_receiver(&head[..head.len() - name.len()], scope, tree, depth + 1)?;
    let twin = methods.iter().find(|m| a_const_method(m) == on_a_const)?;
    returns_const(twin, name)
}

/// Where the parenthesis closing `text` opens.
fn matching_open_parenthesis(text: &str) -> Option<usize> {
    let mut depth = 0i32;
    for (at, c) in text.char_indices().rev() {
        match c {
            ')' => depth += 1,
            '(' => {
                depth -= 1;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ => {}
        }
    }
    None
}

/// Whether a C++ method's declaration writes `const` in what it returns:
/// `const XMLElement* RootElement() const`.
fn returns_const(method: &Entity, name: &str) -> Option<bool> {
    let text = method.source_snippet.as_deref()?;
    let at = text.find(&format!("{name}("))?;
    let returned = &text[..at];
    Some(
        returned
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .any(|w| w == "const"),
    )
}

/// Is a C++ method declared `const` — `) const` before its body?
fn a_const_method(e: &Entity) -> bool {
    let Some(text) = e.source_snippet.as_deref() else {
        return false;
    };
    let header = text.split(['{', ';']).next().unwrap_or(text);
    header.rsplit(')').next().is_some_and(|after| {
        after
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .any(|w| w == "const")
    })
}

/// Whether the last declaration of `name` in a function's text up to a call
/// writes it `const`: `const XMLDocument& cdoc`, `const XMLNode* node = …`.
/// `None` where the text declares no such name — a field, a global.
fn declared_const_in(text: &str, name: &str) -> Option<bool> {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    text.rmatch_indices(name).find_map(|(at, _)| {
        let whole = !text[..at].ends_with(word) && !text[at + name.len()..].starts_with(word);
        let after = text[at + name.len()..].trim_start();
        let ends = after.starts_with(['=', ';', ',', ')', '(', '{', '[']);
        let start = text[..at]
            .rfind(['(', ',', ';', '{', '}', '\n'])
            .map_or(0, |i| i + 1);
        let prefix = text[start..at].trim();
        let typed = prefix.ends_with(|c: char| word(c) || matches!(c, '*' | '&' | '>'))
            && !matches!(prefix, "return" | "else" | "case" | "throw");
        (whole && ends && typed).then(|| prefix.split(|c: char| !word(c)).any(|w| w == "const"))
    })
}

/// The one declaration a Python call runs where the others are `@overload`
/// stubs.
///
/// `@t.overload def invoke(…)` twice, then `def invoke(…)`: the stubs are
/// read by a type checker and never run, and the last is what every call
/// reaches. Asked to choose by arguments, the set of three named none — 30
/// of `ctx.invoke(…)` in click alone.
fn the_implementation_behind_its_overloads<'e>(own: &[&'e Entity]) -> Option<&'e Entity> {
    let stub = |e: &Entity| {
        e.metadata
            .get("decorators")
            .and_then(|d| d.as_array())
            .is_some_and(|all| {
                all.iter().any(|d| {
                    d.get("name")
                        .and_then(|n| n.as_str())
                        .is_some_and(|n| n == "overload" || n.ends_with(".overload"))
                })
            })
    };
    let mut run = own.iter().copied().filter(|e| !stub(e));
    let only = run.next()?;
    (own.len() > 1 && run.next().is_none()).then_some(only)
}

/// Every entity by qualified name, and every callable by `(the bare name of
/// the type it sits in, its name)`.
type MemberIndexes<'e> = (
    HashMap<&'e str, Vec<&'e Entity>>,
    HashMap<(&'e str, &'e str), Vec<&'e Entity>>,
);

/// The two indexes the pass reads declarations from.
fn index_members(entities: &[Entity]) -> MemberIndexes<'_> {
    let mut by_qn_all: HashMap<&str, Vec<&Entity>> = HashMap::new();
    let mut by_owner_name: HashMap<(&str, &str), Vec<&Entity>> = HashMap::new();
    for e in entities {
        by_qn_all
            .entry(e.qualified_name.as_str())
            .or_default()
            .push(e);
        if matches!(e.entity_type, EntityKind::Method | EntityKind::Function) {
            if let Some((owner, _)) = e.qualified_name.rsplit_once("::") {
                let leaf = owner.rsplit("::").next().unwrap_or(owner);
                by_owner_name
                    .entry((leaf, e.name.as_str()))
                    .or_default()
                    .push(e);
            }
        }
    }
    (by_qn_all, by_owner_name)
}

/// The one declaration an in-tree edge reaches among those its name may
/// mean, or nothing where the arguments decide nothing.
///
/// THE TYPE'S OWN OVERLOADS FIRST where an argument's type is unknown: the
/// base's `WriteValue(char?)` outranks the override `WriteValue(object?)`
/// only for an argument known to be a `char?`; for one the reader cannot
/// type, the override the receiver's own class declares is the answer it
/// was before the bases were asked. An explicit interface implementation is
/// reached through the interface alone — `void ICollection<JToken>.Add(JToken)`
/// is not what `c.Add(x)` on a `JContainer` calls, however well the argument
/// fits it — and the one declaration left beside it is still the answer.
fn the_one_among<'e>(
    edge: &CallEdge,
    own: &[&'e Entity],
    by_owner_name: &HashMap<(&str, &str), Vec<&'e Entity>>,
    tree: &Tree,
) -> Option<&'e Entity> {
    let members = the_overload_set(edge, own, by_owner_name, tree);
    if members.len() < 2 {
        return None;
    }
    let members = own_callable(&members);
    let own_first = own.len() < members.len() && !arguments_all_typed(edge, tree);
    if own_first {
        if let Some(winner) = the_one_that_fits(edge, &own_callable(own), tree) {
            return Some(winner);
        }
    }
    the_one_that_fits(edge, &members, tree)
}

/// The declarations a call may reach under its name: the ones under the
/// callee's qualified name, and — where the language resolves overloads
/// across the hierarchy, as Java, C# and Kotlin do — the ones the written
/// bases declare that no nearer declaration hides, nearest first.
fn the_overload_set<'e>(
    edge: &CallEdge,
    own: &[&'e Entity],
    by_owner_name: &HashMap<(&str, &str), Vec<&'e Entity>>,
    tree: &Tree,
) -> Vec<&'e Entity> {
    let mut members: Vec<&Entity> = own.to_vec();
    let nominal = tree
        .facts
        .get(edge.file_path.as_str())
        .is_some_and(|f| subtyping_is_written(f.language));
    if let (true, Some((owner, name))) = (nominal, edge.callee.rsplit_once("::")) {
        let leaf = owner.rsplit("::").next().unwrap_or(owner);
        for base in ancestors_of(leaf, tree) {
            for candidate in by_owner_name.get(&(base, name)).into_iter().flatten() {
                let row = own_row_of(tree, candidate, |f| f.types);
                let hidden = members.iter().any(|m| {
                    std::ptr::eq(*m, *candidate) || own_row_of(tree, m, |f| f.types) == row
                });
                if !hidden {
                    members.push(candidate);
                }
            }
        }
    }
    members
}

/// The type's own declarations under the name, without the explicit
/// interface implementations where anything else remains.
fn own_callable<'e>(own: &[&'e Entity]) -> Vec<&'e Entity> {
    match own.iter().any(|m| !implements_an_interface_explicitly(m)) {
        true => own
            .iter()
            .copied()
            .filter(|m| !implements_an_interface_explicitly(m))
            .collect(),
        false => own.to_vec(),
    }
}

/// Whether every argument of the call has a type the reader knows.
fn arguments_all_typed(edge: &CallEdge, tree: &Tree) -> bool {
    let Some(at_the_call) = tree.facts.get(edge.file_path.as_str()) else {
        return false;
    };
    let Some(basename) = edge.callee.rsplit("::").next() else {
        return false;
    };
    let Some(shapes) = the_one_row(at_the_call.shapes, edge.line_number, basename) else {
        return the_one_row(at_the_call.counts, edge.line_number, basename) == Some(&0);
    };
    shapes
        .iter()
        .all(|shape| type_of_the_argument(shape, edge, at_the_call, tree).is_some())
}

/// One declaration's row in its own file's facts, through the field chosen.
fn own_row_of<'t, T>(
    tree: &'t Tree<'t>,
    member: &Entity,
    rows: impl Fn(&FileFacts<'t>) -> &'t [(u32, String, T)],
) -> Option<&'t T> {
    let facts = tree.facts.get(member.file_path.as_str())?;
    own_row(rows(facts), member)
}

/// The language a declaration is written in.
fn language_of(tree: &Tree, member: &Entity) -> Option<crate::parser::Language> {
    tree.facts
        .get(member.file_path.as_str())
        .map(|f| f.language)
}

/// `(type, field) -> the field's written type`, from every file, where every
/// file that writes the pair writes the same type.
///
/// BY BARE TYPE NAME, so eleven nested `Builder` classes share a key: where
/// their `kdoc` fields are typed `CodeBlock.Builder` in one and `CodeBlock` in
/// another, the pair says nothing, rather than whatever file came last.
pub(crate) fn fields_agreed(files: &[ParsedFile]) -> HashMap<(&str, &str), &str> {
    let mut found: HashMap<(&str, &str), Option<&str>> = HashMap::new();
    for (owner, name, named) in files.iter().flat_map(|pf| pf.facts.fields.iter()) {
        found
            .entry((owner.as_str(), name.as_str()))
            .and_modify(|seen| {
                if *seen != Some(named.as_str()) {
                    *seen = None;
                }
            })
            .or_insert(Some(named.as_str()));
    }
    found
        .into_iter()
        .filter_map(|(key, named)| named.map(|n| (key, n)))
        .collect()
}

/// The facts of one parsed file this module reads.
fn facts_of(pf: &ParsedFile) -> FileFacts<'_> {
    FileFacts {
        arities: &pf.facts.declaration_arities,
        types: &pf.facts.declaration_parameter_types,
        counts: &pf.facts.call_arities,
        shapes: &pf.facts.call_argument_shapes,
        typed_names: &pf.facts.typed_names,
        returns: &pf.facts.declaration_returns,
        type_arguments: &pf.facts.call_type_arguments,
        type_parameters: &pf.facts.declaration_type_parameters,
        uninferable: &pf.facts.uninferable_generics,
        call_bound: &pf.facts.call_bound_names,
        language: pf.language,
    }
}

/// Whether an entity declares a TYPE a value can have.
fn names_a_type(e: &Entity) -> bool {
    matches!(
        e.entity_type,
        EntityKind::Class
            | EntityKind::Interface
            | EntityKind::Struct
            | EntityKind::Enum
            | EntityKind::Trait
    )
}

/// The in-tree declaration each `(file, line, name)` reached, `None` under a
/// key two edges share.
fn what_each_site_reached(edges: &[CallEdge]) -> HashMap<(String, u32, String), Option<String>> {
    let mut found: HashMap<(String, u32, String), Option<String>> = HashMap::new();
    for e in edges {
        if e.resolution != Some(CallResolution::InTree) {
            continue;
        }
        let Some(name) = e.callee.rsplit("::").next() else {
            continue;
        };
        found
            .entry((e.file_path.clone(), e.line_number, name.to_string()))
            .and_modify(|seen| {
                if seen.as_deref() != Some(e.callee.as_str()) {
                    *seen = None;
                }
            })
            .or_insert(Some(e.callee.clone()));
    }
    found
}

/// The one member the call fits, or `None` where fewer or more than one do.
fn the_one_that_fits<'e>(
    edge: &CallEdge,
    members: &[&'e Entity],
    tree: &Tree,
) -> Option<&'e Entity> {
    let at_the_call = tree.facts.get(edge.file_path.as_str())?;
    let basename = the_name_the_call_was_counted_under(edge, at_the_call)?;
    let passed = the_one_row(at_the_call.counts, edge.line_number, basename)?;
    let shapes = the_one_row(at_the_call.shapes, edge.line_number, basename);
    let argument_types: Vec<Option<String>> = shapes
        .map(|shapes| {
            shapes
                .iter()
                .map(|shape| type_of_the_argument(shape, edge, at_the_call, tree))
                .collect()
        })
        .unwrap_or_default();
    let type_arguments = the_one_row(at_the_call.type_arguments, edge.line_number, basename)
        .copied()
        .filter(|written| *written > 0);
    let fitting: Vec<&Entity> = members
        .iter()
        .copied()
        .filter(|m| takes_the_type_arguments(m, type_arguments, tree))
        .filter(|m| fits(m, *passed, &argument_types, tree))
        .filter(|m| deduces_one_type(m, &argument_types, tree))
        .collect();
    let spreads = shapes.is_some_and(|shapes| shapes.contains(&ArgumentShape::Spread));
    let fitting = match spreads {
        true => only_the_variadic(fitting, tree),
        false => before_the_variadic(fitting, tree, &argument_types, *passed),
    };
    let fitting = accessible_from(fitting, edge, tree);
    match fitting.as_slice() {
        [one] => Some(one),
        [] => None,
        // SEVERAL FIT, AND THE ARGUMENTS ARE ALL KNOWN: the most specific is
        // the one the language picks. With an argument of unknown type the
        // narrower overload may not take it at all, and nothing is named.
        // ONE WRITES EXACTLY THE ARGUMENTS' TYPES: `writeTo(directory)` with
        // `directory: Path` is `writeTo(Path)`, whatever `writeTo(File)` is.
        several if the_one_written_for(several, &argument_types, tree).is_some() => {
            the_one_written_for(several, &argument_types, tree)
        }
        several
            if *passed > 0
                && argument_types.iter().all(Option::is_some)
                && !several
                    .iter()
                    .any(|m| fits_by_ignorance(m, &argument_types, tree)) =>
        {
            the_most_specific(several, *passed, tree)
        }
        _ => None,
    }
}

/// The name a call's arguments were counted under: its own, or — for a
/// constructor reached by `: base(…)` or `: this(…)` — the keyword that
/// writes it.
fn the_name_the_call_was_counted_under<'c>(
    edge: &'c CallEdge,
    at_the_call: &FileFacts,
) -> Option<&'c str> {
    let basename = edge.callee.rsplit("::").next()?;
    let a_constructor = edge.callee.rsplit("::").nth(1) == Some(basename);
    if the_one_row(at_the_call.counts, edge.line_number, basename).is_some() || !a_constructor {
        return Some(basename);
    }
    ["base", "this", "super"]
        .into_iter()
        .find(|keyword| the_one_row(at_the_call.counts, edge.line_number, keyword).is_some())
        .or(Some(basename))
}

/// The one declaration whose parameters are written exactly as the
/// arguments' known types are, every argument typed.
fn the_exact_one<'e>(
    several: &[&'e Entity],
    argument_types: &[Option<String>],
    tree: &Tree,
) -> Option<&'e Entity> {
    if argument_types.is_empty() || argument_types.iter().any(Option::is_none) {
        return None;
    }
    let written_so = |member: &&&'e Entity, whole: bool| {
        own_row_of(tree, member, |f| f.types).is_some_and(|parameters| {
            let lengths = if whole {
                parameters.len() == argument_types.len()
            } else {
                parameters.len() > argument_types.len()
            };
            // `char*` IS WRITTEN `char` in a C++ parameter row, which keeps
            // the type and drops the declarator's `*` and `&`.
            lengths
                && argument_types
                    .iter()
                    .zip(parameters)
                    .all(|(argument, parameter)| {
                        argument.as_deref().map(without_the_marks)
                            == Some(without_the_marks(parameter))
                    })
        })
    };
    let only = |whole: bool| {
        let mut found = several.iter().filter(|m| written_so(m, whole));
        let first = found.next()?;
        found.next().is_none().then_some(*first)
    };
    // THE ARGUMENTS WRITE THE FIRST PARAMETERS EXACTLY, the rest defaulted:
    // `XMLTest("x", true, doc.Error())` is `XMLTest(const char*, bool, bool,
    // bool echo = true, bool extraNL = false)`, which `fits` already allowed.
    only(true).or_else(|| only(false))
}

/// The one overload the arguments' types write exactly, or the C++ function
/// a template beside it yields to.
fn the_one_written_for<'e>(
    several: &[&'e Entity],
    argument_types: &[Option<String>],
    tree: &Tree,
) -> Option<&'e Entity> {
    the_exact_one(several, argument_types, tree)
        .or_else(|| a_function_over_its_template(several, argument_types, tree))
}

/// Can a C++ template of one type parameter take the arguments? Every one
/// passed where it writes that parameter must be of one type:
/// `template <class T> XMLTest(const char*, T, T)` takes no `(…, int,
/// XMLError)`, and the call reaches `XMLTest(const char*, bool, bool)`.
fn deduces_one_type(member: &Entity, argument_types: &[Option<String>], tree: &Tree) -> bool {
    if language_of(tree, member) != Some(crate::parser::Language::Cpp)
        || own_row_of(tree, member, |f| f.type_parameters) != Some(&1)
    {
        return true;
    }
    let Some(parameters) = own_row_of(tree, member, |f| f.types) else {
        return true;
    };
    let mut deduced = argument_types
        .iter()
        .zip(parameters)
        .filter(|(_, p)| *p == "?")
        .filter_map(|(a, _)| a.as_deref().map(without_the_marks));
    let Some(first) = deduced.next() else {
        return true;
    };
    deduced.all(|other| other == first)
}

/// The one C++ function that is not a template and takes the known arguments
/// exactly, where every template beside it takes each unknown argument
/// through a type parameter a known argument fixes to what the function
/// takes there.
///
/// `XMLTest("Dream", "xml version", doc.FirstChild()->Value())` beside
/// `XMLTest(const char*, const char*, const char*, bool = true)` and
/// `template <class T> XMLTest(const char*, T, T, bool = true)`: `"xml
/// version"` makes `T` a `const char*`, the template then writes the
/// function's own signature, and C++ prefers the function that is not a
/// template.
fn a_function_over_its_template<'e>(
    several: &[&'e Entity],
    argument_types: &[Option<String>],
    tree: &Tree,
) -> Option<&'e Entity> {
    let row = |m: &Entity| own_row_of(tree, m, |f| f.types);
    let cpp = several
        .iter()
        .all(|m| language_of(tree, m) == Some(crate::parser::Language::Cpp));
    if !cpp || argument_types.iter().all(Option::is_some) {
        return None;
    }
    let (templates, plain): (Vec<&&Entity>, Vec<&&Entity>) = several
        .iter()
        .partition(|m| row(m).is_some_and(|r| r.iter().any(|p| p == "?")));
    let exact = |r: &Vec<String>| {
        r.len() >= argument_types.len()
            && argument_types.iter().zip(r).all(|(a, p)| {
                a.as_deref()
                    .is_none_or(|a| without_the_marks(a) == without_the_marks(p))
            })
    };
    let mut exact_ones = plain.iter().filter(|m| row(m).is_some_and(exact));
    let (Some(function), None) = (exact_ones.next(), exact_ones.next()) else {
        return None;
    };
    let takes = row(function)?;
    let fixed = |r: &Vec<String>, unknown: usize| {
        r.get(unknown).is_some_and(|p| p == "?")
            && argument_types.iter().enumerate().any(|(known, a)| {
                a.is_some()
                    && r.get(known).is_some_and(|p| p == "?")
                    && takes.get(known).map(|t| without_the_marks(t))
                        == takes.get(unknown).map(|t| without_the_marks(t))
            })
    };
    let unknown: Vec<usize> = (0..argument_types.len())
        .filter(|i| argument_types[*i].is_none())
        .collect();
    let every_template_fixed = !templates.is_empty()
        && templates
            .iter()
            .all(|t| row(t).is_some_and(|r| unknown.iter().all(|i| fixed(r, *i))));
    every_template_fixed.then_some(**function)
}

/// A type as a C++ parameter row writes it: no nullable mark, no `*` or `&`.
fn without_the_marks(t: &str) -> &str {
    bare(t.trim_end_matches('?')).trim_end_matches(['*', '&'])
}

/// Does a declaration take the arguments only because nothing is known of
/// two foreign types — `typeof(X)`, a `Type`, against `Import(JsonElement)`?
/// Fitting so, it may not take them at all, and is no candidate to be the
/// most specific.
fn fits_by_ignorance(member: &Entity, argument_types: &[Option<String>], tree: &Tree) -> bool {
    // C# ONLY: Kotlin's and Java's overloads pair foreign types the
    // platform relates — `String` and `CharSequence` — far more often.
    if language_of(tree, member) != Some(crate::parser::Language::CSharp) {
        return false;
    }
    let Some(parameters) = own_row_of(tree, member, |f| f.types) else {
        return false;
    };
    argument_types.iter().enumerate().any(|(i, argument)| {
        let (Some(argument), Some(parameter)) = (argument.as_deref(), parameter_at(parameters, i))
        else {
            return false;
        };
        let (a, p) = (
            bare(argument.trim_end_matches('?')),
            bare(parameter.trim_end_matches('?')),
        );
        a != p
            && !TAKES_ANYTHING.contains(&p)
            && p.len() > 1
            && !CLOSED.contains(&a)
            && !CLOSED.contains(&p)
            && !tree.declared.contains(a)
            && !tree.declared.contains(p)
    })
}

/// The class a call is written in, by its name, read from the entities: see
/// [`crate::caller_scope`]. `A::outer::run`, the anonymous `Runnable`'s
/// `run`, is in `A`.
fn the_callers_class<'c>(edge: &'c CallEdge, tree: &Tree) -> Option<&'c str> {
    crate::caller_scope::enclosing_class_name(&edge.caller, |qn| {
        let all = tree.overloads.get(qn)?;
        all.iter()
            .find(|e| crate::dispatch::a_base_kind(&e.entity_type))
            .or_else(|| all.first())
            .map(|e| e.entity_type.clone())
    })
}

/// The declarations the caller may reach: a `private` member from inside
/// its own type, a `protected` one from inside that type or a type that
/// extends it. `s1.Equals(s2)` from a test reaches `Equals(object)` and not
/// the `protected bool Equals(NamingStrategy)` beside it. Where none is
/// accessible the set stands, since the reader may have misjudged.
fn accessible_from<'e>(fitting: Vec<&'e Entity>, edge: &CallEdge, tree: &Tree) -> Vec<&'e Entity> {
    use crate::models::Visibility;
    let callers_class = the_callers_class(edge, tree).unwrap_or("");
    let may_reach = |m: &Entity| {
        let (owner, _) = m.qualified_name.rsplit_once("::").unwrap_or(("", ""));
        let owner_leaf = owner.rsplit("::").next().unwrap_or(owner);
        match m.visibility {
            Visibility::Public => true,
            // BY CLASS, not by file: C++ defines `Table::Open` in `table.cc`
            // and declares its private `Table(Rep*)` in `table.h`.
            Visibility::Private => {
                !owner_leaf.is_empty()
                    && (callers_class == owner_leaf
                        || edge.caller.contains(&format!("::{owner_leaf}::")))
            }
            Visibility::Protected => {
                callers_class == owner_leaf
                    || ancestors_of(callers_class, tree).contains(&owner_leaf)
            }
        }
    };
    if fitting.iter().any(|m| may_reach(m)) {
        fitting.into_iter().filter(|m| may_reach(m)).collect()
    } else {
        fitting
    }
}

/// Whether a declaration has as many type parameters as the call writes
/// type arguments. A call that writes none says nothing: the language infers.
fn takes_the_type_arguments(member: &Entity, written: Option<usize>, tree: &Tree) -> bool {
    let Some(written) = written else {
        // A CALL THAT WRITES NONE cannot reach a generic method whose type
        // parameters only its return mentions: C# infers from the arguments
        // alone (`collect_uninferable_generics`).
        return own_row_of(tree, member, |f| f.uninferable).is_none();
    };
    // C++ DEDUCES THE REST: `write_padded<char>(out, size, f)` names the first
    // of three template parameters, and the arguments give the other two.
    let deduced = language_of(tree, member) == Some(crate::parser::Language::Cpp);
    own_row_of(tree, member, |f| f.type_parameters)
        .is_none_or(|own| *own == written || (deduced && written < *own))
}

/// Whether an entity is a C# explicit interface implementation, which only
/// the interface's own type reaches.
fn implements_an_interface_explicitly(e: &Entity) -> bool {
    e.metadata
        .get("explicit_interface")
        .is_some_and(|v| v.as_bool() == Some(true))
}

/// Whether a declaration takes any number of arguments.
fn is_variadic(member: &Entity, tree: &Tree) -> bool {
    own_row_of(tree, member, |f| f.arities).is_some_and(|(_, _, most)| *most == usize::MAX)
}

/// The variadic declarations alone: a spread argument reaches no other.
fn only_the_variadic<'e>(fitting: Vec<&'e Entity>, tree: &Tree) -> Vec<&'e Entity> {
    fitting
        .into_iter()
        .filter(|m| is_variadic(m, tree))
        .collect()
}

/// The declarations that fit WITHOUT spreading the arguments over a
/// variadic, where there is one: Java and Kotlin try the fixed-arity
/// overloads first and reach `emitCode(format, vararg args)` only when
/// `emitCode(s: String)` does not take the call. A language that bounds no
/// parameter list keeps every candidate.
fn before_the_variadic<'e>(
    fitting: Vec<&'e Entity>,
    tree: &Tree,
    argument_types: &[Option<String>],
    passed: usize,
) -> Vec<&'e Entity> {
    if fitting.len() < 2 {
        return fitting;
    }
    // A FIXED-ARITY CANDIDATE THAT CERTAINLY TAKES THE CALL: every argument
    // whose type is unknown lands on a parameter that takes anything.
    // `FormatWith(provider, object? arg0)` takes `(CultureInfo.InvariantCulture,
    // x)` whatever the culture's type is; `addModifiers(Iterable<KModifier>)`
    // may not take `KModifier.OVERRIDE`, and the `vararg` beside it stays.
    let certainly_applicable = |m: &Entity| {
        !is_variadic(m, tree)
            && own_row_of(tree, m, |f| f.types).is_some_and(|row| {
                (0..passed).all(|i| {
                    argument_types.get(i).is_some_and(Option::is_some)
                        || parameter_at(row, i).is_none_or(|p| {
                            TAKES_ANYTHING.contains(&p.trim_end_matches('?')) || p == "?"
                        })
                })
            })
    };
    if !fitting.iter().any(|m| certainly_applicable(m)) {
        return fitting;
    }
    fitting
        .into_iter()
        .filter(|m| !is_variadic(m, tree))
        .collect()
}

/// Among several declarations the call fits, the one every other could
/// take a call to — Java's and C#'s "most specific" overload — where the
/// written hierarchy settles it: `g(Sub)` over `g(Base)` for a `Sub`. Where
/// the hierarchy does not say, none is named.
fn the_most_specific<'e>(fitting: &[&'e Entity], passed: usize, tree: &Tree) -> Option<&'e Entity> {
    let rows: Vec<(&Entity, &Vec<String>)> = fitting
        .iter()
        .filter_map(|m| own_row_of(tree, m, |f| f.types).map(|row| (*m, row)))
        .collect();
    if rows.len() != fitting.len() {
        return None;
    }
    let nominal = language_of(tree, fitting[0]).is_some_and(subtyping_is_written);
    let narrower = |a: &[String], b: &[String]| {
        (0..passed).all(|i| match (parameter_at(a, i), parameter_at(b, i)) {
            (Some(pa), Some(pb)) => nominal && at_least_as_specific(pa, pb, tree),
            _ => false,
        })
    };
    let mut found = rows
        .iter()
        .filter(|(_, own)| rows.iter().all(|(_, other)| narrower(own, other)));
    let first = found.next()?;
    found.next().is_none().then_some(first.0)
}

/// Whether a parameter of type `a` is at least as specific as one of type
/// `b`: the same type, `b` takes anything, `a` is listed as passable to `b`
/// (a `Class` is a `Type`, an `int` an `Integer`, a `double` a `Number`),
/// or this tree writes `b` among `a`'s bases.
fn at_least_as_specific(a: &str, b: &str, tree: &Tree) -> bool {
    let (a_nullable, b_nullable) = (a.ends_with('?'), b.ends_with('?'));
    let (a, b) = (a.trim_end_matches('?'), b.trim_end_matches('?'));
    // `T` OVER `T?`, NEVER THE REVERSE. `WriteValue(uint)` and
    // `WriteValue(uint?)` both take a `uint`, and C# names the first: an
    // identity conversion is better than a nullable one. Read as the same
    // type, each was as specific as the other and neither was named — 402 of
    // Newtonsoft.Json's `WriteValue` calls. A reference type's `?` is an
    // annotation and C# cannot declare both, so the rule only meets value
    // types.
    if a == b {
        return !a_nullable || b_nullable;
    }
    if TAKES_ANYTHING.contains(&b) || b.len() == 1 {
        return true;
    }
    if also_accepts(a).contains(&b) {
        return true;
    }
    let (a, b) = (bare(a), bare(b));
    tree.declared.contains(a) && ancestors_of(a, tree).contains(&b)
}

/// The row recorded for this call, where the line records exactly one call
/// of that name. Two calls to one name on one line say nothing.
fn the_one_row<'r, T: PartialEq>(
    rows: &'r [(u32, String, T)],
    line: u32,
    name: &str,
) -> Option<&'r T> {
    let mut found = rows
        .iter()
        .filter(|(seen, called, _)| *seen == line && called == name)
        .map(|(_, _, value)| value);
    let first = found.next()?;
    // TWO CALLS OF ONE NAME ON ONE LINE that pass alike — `emitCode(", ")`
    // and `emitCode(" where ")` — answer alike.
    found.all(|other| other == first).then_some(first)
}

/// Whether one declaration can take what the call passes: the count within
/// its bounds, and no written argument type its parameter type refuses.
fn fits(member: &Entity, passed: usize, argument_types: &[Option<String>], tree: &Tree) -> bool {
    let Some((declared, fewest, most)) = own_row_of(tree, member, |f| f.arities) else {
        return true;
    };
    if passed < the_fewest_the_class_declares(member, *declared, *fewest, tree) || passed > *most {
        return false;
    }
    let Some(parameters) = own_row_of(tree, member, |f| f.types) else {
        return true;
    };
    let nominal = language_of(tree, member).is_some_and(subtyping_is_written);
    argument_types.iter().enumerate().all(|(i, argument)| {
        match (argument, parameter_at(parameters, i)) {
            (Some(a), Some(p)) => compatible(a, p, tree, nominal),
            _ => true,
        }
    })
}

/// What a C++ member defined outside its class may be called with at least.
///
/// `XMLError XMLDocument::Parse( const char* xml, size_t nBytes )` in the
/// `.cpp` repeats none of the defaults `tinyxml2.h` writes — `nBytes =
/// static_cast<size_t>(-1)` — so `doc.Parse(xml)` fitted no overload: 111 of
/// tinyxml2's calls. The declaration in the class body with as many
/// parameters says how few may be passed.
fn the_fewest_the_class_declares(
    member: &Entity,
    declared: usize,
    fewest: usize,
    tree: &Tree,
) -> usize {
    let Some(class) = member.qualified_name.rsplit("::").nth(1) else {
        return fewest;
    };
    tree.declared_in_the_class
        .get(&(class, member.name.as_str()))
        .into_iter()
        .flatten()
        .filter(|(count, _, _)| *count == declared)
        .map(|(_, least, _)| *least)
        .fold(fewest, usize::min)
}

/// The enum each variant belongs to, where one enum alone declares it.
fn index_enum_variants(entities: &[Entity]) -> HashMap<&str, &str> {
    let mut found: HashMap<&str, Option<&str>> = HashMap::new();
    for e in entities
        .iter()
        .filter(|e| e.entity_type == EntityKind::Enum)
    {
        let variants = e.metadata.get("variants").and_then(|v| v.as_array());
        for variant in variants.into_iter().flatten() {
            let Some(name) = variant.get("name").and_then(|n| n.as_str()) else {
                continue;
            };
            found
                .entry(name)
                .and_modify(|seen| {
                    if *seen != Some(e.name.as_str()) {
                        *seen = None;
                    }
                })
                .or_insert(Some(e.name.as_str()));
        }
    }
    found
        .into_iter()
        .filter_map(|(v, e)| e.map(|e| (v, e)))
        .collect()
}

/// Every declaration's arity inside a C++ class body, by class and member.
fn index_class_declarations<'a>(
    entities: &'a [Entity],
    files: &'a [ParsedFile],
) -> HashMap<(&'a str, &'a str), Vec<Arity>> {
    let by_file: HashMap<&str, &ParsedFile> = files
        .iter()
        .filter(|pf| pf.language == crate::parser::Language::Cpp)
        .map(|pf| (pf.file_path.as_str(), pf))
        .collect();
    let mut found: HashMap<(&str, &str), Vec<Arity>> = HashMap::new();
    for class in entities.iter().filter(|e| names_a_type(e)) {
        let (Some(pf), Some(end)) = (by_file.get(class.file_path.as_str()), class.end_line) else {
            continue;
        };
        for (line, name, arity) in &pf.facts.declaration_arities {
            if class.line_number <= *line && *line <= end {
                found
                    .entry((class.name.as_str(), name.as_str()))
                    .or_default()
                    .push(*arity);
            }
        }
    }
    found
}

/// The languages whose class types relate only as their declarations write
/// — `extends`, `implements`, `:` — so that the written hierarchy decides
/// whether one may be passed as another. C++ templates and duck-typed
/// languages are not among them.
fn subtyping_is_written(language: crate::parser::Language) -> bool {
    use crate::parser::Language::{CSharp, Java, Kotlin};
    matches!(language, Java | CSharp | Kotlin)
}

/// The parameter type at a position, the last one standing for a variadic.
fn parameter_at(parameters: &[String], i: usize) -> Option<&str> {
    parameters
        .get(i)
        .or_else(|| parameters.last())
        .map(String::as_str)
        .filter(|p| !p.is_empty())
}

/// A declaration's own row among a file's: the first with its name inside its
/// span, which is its header rather than a nested declaration's.
fn own_row<'r, T>(rows: &'r [(u32, String, T)], member: &Entity) -> Option<&'r T> {
    rows.iter()
        .filter(|(line, name, _)| {
            *name == member.name
                && member.line_number <= *line
                && member.end_line.is_none_or(|last| *line <= last)
        })
        .min_by_key(|(line, _, _)| *line)
        .map(|(_, _, value)| value)
}

/// The type an argument has, where its syntax or the tree says: a literal's,
/// a construction's, a plain name's written declaration type, what the
/// declaration a call reached returns, the caller's own class for `this`.
fn type_of_the_argument(
    shape: &ArgumentShape,
    edge: &CallEdge,
    facts: &FileFacts,
    tree: &Tree,
) -> Option<String> {
    let line = edge.line_number;
    match shape {
        ArgumentShape::Literal(named) => Some((*named).to_string()),
        ArgumentShape::Typed(named) => Some(named.clone()),
        ArgumentShape::Name(name) => facts
            .typed_names
            .iter()
            .filter(|(from, to, bound, _)| bound == name && *from <= line && line <= *to)
            .min_by_key(|(from, to, _, _)| to - from)
            .map(|(_, _, _, written)| crate::parser::type_spelling(written))
            .or_else(|| what_a_call_filled_it_with(name, edge, facts, tree))
            .or_else(|| a_member_of_the_callers_class(name, edge, facts, tree))
            .or_else(|| {
                tree.enum_of_variant
                    .get(name.as_str())
                    .map(|e| (*e).to_string())
            })
            .or_else(|| a_cpp_parameter_of_the_caller(name, edge, tree)),
        ArgumentShape::Call(name) => what_a_call_returns(&edge.file_path, line, name, facts, tree),
        ArgumentShape::Lambda => Some(LAMBDA.to_string()),
        ArgumentShape::Unknown | ArgumentShape::Spread => None,
        other => type_the_tree_knows(other, edge, tree),
    }
}

/// `XMLUtil::ToStr(v, buf, BUF_SIZE)` inside `SetText(int v)`: a C++ name the
/// caller takes as a parameter has the type its declaration writes there —
/// a primitive too, which no other row of the file types.
fn a_cpp_parameter_of_the_caller(name: &str, edge: &CallEdge, tree: &Tree) -> Option<String> {
    let line = edge.line_number;
    let caller = tree
        .overloads
        .get(edge.caller.as_str())
        .and_then(|all| {
            all.iter().copied().find(|e| {
                e.file_path == edge.file_path
                    && e.line_number <= line
                    && e.end_line.is_none_or(|end| line <= end)
            })
        })
        .or_else(|| tree.by_qn.get(edge.caller.as_str()).copied())?;
    if language_of(tree, caller) != Some(crate::parser::Language::Cpp) {
        return None;
    }
    let at = caller.parameters.iter().position(|p| p == name)?;
    let written = own_row_of(tree, caller, |f| f.types)?.get(at)?;
    (!written.is_empty() && written != "?").then(|| written.clone())
}

/// `printer.Write(Function)` inside `ScriptAnonymousFunction`: a C# or Java
/// name no local binds is a field or property of the caller's class or of a
/// base of it, typed where it is declared.
fn a_member_of_the_callers_class(
    name: &str,
    edge: &CallEdge,
    facts: &FileFacts,
    tree: &Tree,
) -> Option<String> {
    if !matches!(
        facts.language,
        crate::parser::Language::CSharp | crate::parser::Language::Java
    ) {
        return None;
    }
    let class = the_callers_class(edge, tree)?;
    std::iter::once(class)
        .chain(ancestors_of(class, tree))
        .find_map(|owner| tree.fields.get(&(owner, name)))
        .map(|named| crate::parser::type_spelling(named))
}

/// `var yaml = serializer.Serialize(x);` then `Deserialize(yaml)`: what the
/// call that filled the name reached returns.
fn what_a_call_filled_it_with(
    name: &str,
    edge: &CallEdge,
    facts: &FileFacts,
    tree: &Tree,
) -> Option<String> {
    let line = edge.line_number;
    let (_, _, _, at, called) = facts
        .call_bound
        .iter()
        .filter(|(from, to, bound, _, _)| bound == name && *from <= line && line <= *to)
        .min_by_key(|(from, to, _, _, _)| to - from)?;
    what_a_call_returns(&edge.file_path, *at, called, facts, tree)
}

/// What the call to `name` on `line` returns: the type every overload of
/// what it reached that takes as many arguments as it passes says it
/// returns, where they agree — `Serialize(obj)` is the `string
/// Serialize(object)`, whatever `Serialize(writer, obj)` returns.
fn what_a_call_returns(
    file: &str,
    line: u32,
    name: &str,
    facts: &FileFacts,
    tree: &Tree,
) -> Option<String> {
    // `rowIndex.ToString(culture)` IS A STRING, in every language with a
    // `ToString` on every value, whatever the receiver.
    if matches!(name, "ToString" | "toString") {
        return Some(crate::parser::string_literal_type(facts.language).to_string());
    }
    if facts.language == crate::parser::Language::Kotlin {
        if let Some(named) = a_kotlin_collection_call(name) {
            return Some(named.to_string());
        }
    }
    let reached = tree
        .reached
        .get(&(file.to_string(), line, name.to_string()))?
        .as_deref()?;
    let overloads = tree
        .overloads
        .get(reached)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let by_count = matches!(
        facts.language,
        crate::parser::Language::CSharp | crate::parser::Language::Java
    );
    let Some(passed) = the_one_row(facts.counts, line, name)
        .copied()
        .filter(|_| by_count && overloads.len() > 1)
    else {
        return what_it_returns(reached, tree);
    };
    let returned: HashSet<String> = overloads
        .iter()
        .filter(|member| {
            tree.facts
                .get(member.file_path.as_str())
                .and_then(|theirs| own_row(theirs.arities, member))
                .is_some_and(|(_, fewest, most)| *fewest <= passed && passed <= *most)
        })
        .filter_map(|member| what_this_one_returns(member, tree))
        .collect();
    let mut agreed = returned.into_iter();
    match (agreed.next(), agreed.next()) {
        (Some(only), None) => Some(only),
        // NONE TAKES THAT COUNT as this reader counts it — a trailing
        // lambda, a default — and the declaration's own row answers.
        (None, _) => what_it_returns(reached, tree),
        _ => None,
    }
}

/// The type of `this` and of a static field, which the tree knows and the
/// call's own file need not: the caller's class, the field's written type.
fn type_the_tree_knows(shape: &ArgumentShape, edge: &CallEdge, tree: &Tree) -> Option<String> {
    match shape {
        ArgumentShape::This => edge
            .caller
            .rsplit("::")
            .nth(1)
            .filter(|own| tree.declared.contains(own))
            .map(str::to_string),
        ArgumentShape::Static(owner, field) => tree
            .fields
            .get(&(owner.as_str(), field.as_str()))
            .map(|named| crate::parser::type_spelling(named)),
        _ => None,
    }
}

/// The type a reached declaration says it returns, by the row its own file
/// recorded for its header line.
fn what_it_returns(reached: &str, tree: &Tree) -> Option<String> {
    what_this_one_returns(tree.by_qn.get(reached)?, tree)
}

/// What one declaration says it returns.
fn what_this_one_returns(entity: &Entity, tree: &Tree) -> Option<String> {
    // `emitCode(CodeBlock())`: a call that reached a TYPE constructs one.
    if names_a_type(entity) {
        return Some(entity.name.clone());
    }
    let rows = tree.facts.get(entity.file_path.as_str())?.returns;
    let (_, _, returned) = rows
        .iter()
        .filter(|(line, name, _)| {
            *name == entity.name
                && entity.line_number <= *line
                && entity.end_line.is_none_or(|last| *line <= last)
        })
        .min_by_key(|(line, _, _)| *line)?;
    let spelled = crate::parser::type_spelling(returned);
    // `<T> T same(T t)` returns whatever it was given, which this says
    // nothing about.
    if spelled.len() == 1 || TAKES_ANYTHING.contains(&spelled.as_str()) {
        return None;
    }
    Some(spelled)
}

/// What Kotlin's standard collection calls hand back, whatever they are
/// called on: `list.toMutableList()` is a `MutableList`, `m.mapValues { … }`
/// a `Map`.
fn a_kotlin_collection_call(name: &str) -> Option<&'static str> {
    const RETURNS: &[(&[&str], &str)] = &[
        (&["toMutableList"], "MutableList"),
        (
            &[
                "toList",
                "map",
                "filter",
                "mapNotNull",
                "flatMap",
                "sorted",
                "sortedBy",
            ],
            "List",
        ),
        (&["toMutableMap"], "MutableMap"),
        (
            &["toMap", "mapValues", "mapKeys", "associate", "associateBy"],
            "Map",
        ),
        (&["toSet"], "Set"),
        (&["toMutableSet"], "MutableSet"),
        (&["toTypedArray"], "Array"),
        (&["toInt"], "Int"),
        (&["toLong"], "Long"),
        (&["toFloat"], "Float"),
        (&["toDouble"], "Double"),
    ];
    RETURNS
        .iter()
        .find(|(names, _)| names.contains(&name))
        .map(|(_, returned)| *returned)
}

/// The spelling an argument that is a function with no name carries.
const LAMBDA: &str = "<lambda>";

/// The parameter types that take anything, in the languages that overload.
const TAKES_ANYTHING: &[&str] = &[
    "Object", "object", "any", "unknown", "dynamic", "auto", "T", "E", "K", "V", "R", "U", "Any",
    "Any?",
];

/// What a literal or written type may be passed to, beyond itself: boxing,
/// widening, the supertypes a string has. Anything not listed is compared by
/// name.
const ALSO_ACCEPTS: &[(&str, &[&str])] = &[
    (
        "int",
        &[
            "Integer", "long", "Long", "double", "Double", "float", "Float", "short", "byte",
            "Number", "Int", "size_t", "unsigned", "int64_t", "int32_t", "uint32_t", "uint64_t",
            "Int32", "Int64",
        ],
    ),
    (
        "long",
        &[
            "Long", "double", "float", "Number", "int64_t", "uint64_t", "Int64", "size_t",
        ],
    ),
    // C#'s implicit numeric conversions from its unsigned and signed-byte
    // keywords (the C# specification, "Implicit numeric conversions").
    ("uint", &["long", "ulong", "float", "double", "decimal"]),
    ("ulong", &["float", "double", "decimal"]),
    (
        "ushort",
        &["int", "uint", "long", "ulong", "float", "double", "decimal"],
    ),
    (
        "sbyte",
        &["short", "int", "long", "float", "double", "decimal"],
    ),
    ("double", &["Double", "Number"]),
    ("float", &["Float", "double", "Double", "Number"]),
    ("char", &["Character", "int", "long", "Char"]),
    ("boolean", &["Boolean", "bool", "Boolean?"]),
    (
        "String",
        &["CharSequence", "Comparable", "Serializable", "String?"],
    ),
    (
        "string",
        &["object", "String", "IComparable", "IEnumerable"],
    ),
    ("str", &["String?"]),
    (
        "char*",
        &[
            "std::string",
            "string",
            "std::string_view",
            "string_view",
            "basic_string",
        ],
    ),
    ("number", &["Number"]),
    // `String.class` is a `Class`, which is a `Type`.
    (
        "Class",
        &["Type", "Object", "AnnotatedElement", "GenericDeclaration"],
    ),
    (
        "null",
        &[
            "String",
            "Object",
            "Integer",
            "Long",
            "Double",
            "Float",
            "Character",
            "Boolean",
        ],
    ),
];

/// The types a given one may also be passed to.
fn also_accepts(argument: &str) -> &'static [&'static str] {
    ALSO_ACCEPTS
        .iter()
        .find(|(from, _)| *from == argument)
        .map(|(_, to)| *to)
        .unwrap_or(&[])
}

/// The types whose values nothing else can be: primitives, their boxes, the
/// string types and `null`. Two CLASS types are open — one may extend the
/// other, which the spelling does not say — and refuse each other never.
const CLOSED: &[&str] = &[
    "int",
    "long",
    "double",
    "decimal",
    "float",
    "char",
    "boolean",
    "bool",
    "short",
    "byte",
    // C#'s other integral keywords: value types the language names, so a
    // `uint?` argument is refused by `WriteValue(uint)` as a `decimal?` is.
    "uint",
    "ulong",
    "ushort",
    "sbyte",
    "null",
    "Integer",
    "Long",
    "Double",
    "Float",
    "Character",
    "Boolean",
    "Short",
    "Byte",
    "String",
    "string",
    "str",
    "std::string",
    "string_view",
    "std::string_view",
    "char*",
    "basic_string",
    "number",
    "Int",
    "Char",
    "Int32",
    "Int64",
    "size_t",
    "unsigned",
    "int64_t",
    "int32_t",
    "uint32_t",
    "uint64_t",
    "i8",
    "i16",
    "i32",
    "i64",
    "u8",
    "u16",
    "u32",
    "u64",
    "usize",
    "isize",
    "f32",
    "f64",
    "float64",
    "float32",
    "int64",
    "int32",
    "Class",
    // Kotlin's class reference: not a `java.lang.Class`, and no type the
    // tree declares.
    "KClass",
];

/// The primitive parameter types a `null` cannot be passed to.
const PRIMITIVES: &[&str] = &[
    "int", "long", "double", "float", "boolean", "char", "short", "byte", "bool", "uint", "ulong",
    "ushort", "sbyte",
];

/// Whether an argument of this type may be passed to a parameter of that
/// type, as far as the spelling says. A parameter whose type is unknown, a
/// type variable or `Object` refuses nothing. Two class types refuse each
/// other never, because one may extend the other. A closed type — a
/// literal's, a primitive, a string — is refused by a closed parameter of
/// another spelling unless boxing, widening or a listed supertype allows it,
/// and by a class parameter unless it is one a literal may be passed to.
fn compatible(argument: &str, parameter: &str, tree: &Tree, nominal: bool) -> bool {
    if a_nullable_value_refuses(argument, parameter) {
        return false;
    }
    let (argument, parameter) = (
        argument.trim_end_matches('?'),
        parameter.trim_end_matches('?'),
    );
    if argument == LAMBDA {
        return a_lambda_fits(parameter, tree);
    }
    // `?` IS A TYPE PARAMETER, `T value` under `template <class T>`: it
    // takes anything, and is empty once its mark is trimmed.
    if TAKES_ANYTHING.contains(&parameter) || parameter.len() <= 1 {
        return true;
    }
    if !CLOSED.contains(&argument) && !CLOSED.contains(&parameter) {
        // A VALUE TYPED `object` passes where `object` is written and nowhere
        // narrower: `Import(object? obj)`, not `Import(JsonElement json)`.
        return !nominal
            || (!matches!(argument, "object" | "Object")
                && a_class_may_be_passed_as(argument, parameter, tree));
    }
    if argument == "null" {
        return !PRIMITIVES.contains(&parameter);
    }
    a_closed_type_fits(argument, parameter)
}

/// A NULLABLE VALUE IS NOT THE VALUE. C#'s `decimal? value` passes to
/// `WriteValue(decimal? value)` and not to `WriteValue(decimal value)`; a
/// `decimal` passes to both. A nullable reference is its reference.
fn a_nullable_value_refuses(argument: &str, parameter: &str) -> bool {
    argument.ends_with('?')
        && !parameter.ends_with('?')
        && CLOSED.contains(&argument.trim_end_matches('?'))
}

/// A FUNCTION WITH NO NAME needs a parameter that is a function type or an
/// interface: no closed type takes one, `Object` does not either, and a
/// class this tree declares does not.
fn a_lambda_fits(parameter: &str, tree: &Tree) -> bool {
    !CLOSED.contains(&parameter)
        && parameter != "Object"
        && parameter != "object"
        && !tree.concrete.contains(bare(parameter))
}

/// A closed argument type against a parameter: the same spelling, a listed
/// boxing or widening, one spelling under a path, a `char*` into any string
/// of chars.
fn a_closed_type_fits(argument: &str, parameter: &str) -> bool {
    argument == parameter
        || also_accepts(argument).contains(&parameter)
        || same_type_under_a_path(argument, parameter)
        || (argument == "char*" && parameter.contains("char"))
}

/// Two CLASS types: whether a value of the first may be passed where the
/// second is written, as far as this tree's written hierarchy says.
///
/// Both declared here: the second is the first or one of its written bases,
/// transitively. The first declared and the second not: only where the
/// first's ancestry reaches a type this tree does not declare — an external
/// base the parameter's type may be above. The first not declared and the
/// second declared: never, since nothing outside this tree extends a type
/// inside it. Neither declared: nothing is known, and nothing is refused.
fn a_class_may_be_passed_as(argument: &str, parameter: &str, tree: &Tree) -> bool {
    let (a, p) = (bare(argument), bare(parameter));
    if a == p || same_type_under_a_path(argument, parameter) {
        return true;
    }
    match (tree.declared.contains(a), tree.declared.contains(p)) {
        (true, true) => ancestors_of(a, tree).contains(&p),
        (true, false) => ancestors_of(a, tree)
            .iter()
            .any(|base| !tree.declared.contains(base)),
        (false, true) => false,
        (false, false) => true,
    }
}

/// The last segment of a dotted or scoped type: `Outer.Inner` is `Inner`.
fn bare(named: &str) -> &str {
    named.rsplit(['.', ':']).next().unwrap_or(named)
}

/// Every written base of a declared type, transitively, by bare name.
fn ancestors_of<'t>(named: &'t str, tree: &'t Tree) -> Vec<&'t str> {
    let mut found: Vec<&str> = Vec::new();
    let mut pending = vec![named];
    while let Some(current) = pending.pop() {
        let Some(bases) = tree.bases.get(current) else {
            continue;
        };
        for base in bases {
            let base = bare(base);
            if !found.contains(&base) && found.len() < 64 {
                found.push(base);
                pending.push(base);
            }
        }
    }
    found
}

/// `java.lang.String` and `String`, `std::string` and `string`: one type,
/// one of them written with its path.
fn same_type_under_a_path(a: &str, b: &str) -> bool {
    a.ends_with(&format!(".{b}"))
        || b.ends_with(&format!(".{a}"))
        || a.ends_with(&format!("::{b}"))
        || b.ends_with(&format!("::{a}"))
}

#[cfg(test)]
mod tests {
    use super::{compatible, Tree};
    use std::collections::HashMap;

    /// A tree declaring `JsonElement`, `JsonObject extends JsonElement` and
    /// `Reader extends java.io.Reader`, nothing else.
    fn tree(bases: &HashMap<String, Vec<String>>) -> Tree<'_> {
        Tree {
            facts: HashMap::new(),
            declared: ["JsonElement", "JsonObject", "JsonReader"]
                .into_iter()
                .collect(),
            concrete: ["JsonElement", "JsonObject", "JsonReader"]
                .into_iter()
                .collect(),
            bases,
            reached: HashMap::new(),
            by_qn: HashMap::new(),
            overloads: HashMap::new(),
            fields: HashMap::new(),
            declared_in_the_class: HashMap::new(),
            enum_of_variant: HashMap::new(),
            cpp_methods_by_name: HashMap::new(),
        }
    }

    #[test]
    fn a_literal_fits_its_boxed_and_widened_parameters_and_no_other() {
        let bases = HashMap::new();
        let t = tree(&bases);
        assert!(compatible("int", "int", &t, true));
        assert!(compatible("int", "Integer", &t, true));
        assert!(compatible("int", "long", &t, true));
        assert!(!compatible("int", "String", &t, true));
        assert!(compatible("String", "CharSequence", &t, true));
        assert!(compatible("String", "java.lang.String", &t, true));
        assert!(!compatible("String", "int", &t, true));
        assert!(compatible("null", "String", &t, true));
        assert!(!compatible("null", "int", &t, true));
        assert!(compatible("Foo", "T", &t, true));
        assert!(compatible("Foo", "Object", &t, true));
        // A class into a primitive or a string, and the reverse: never.
        assert!(!compatible("Foo", "int", &t, true));
        assert!(!compatible("Foo", "String", &t, true));
        assert!(!compatible("int", "Foo", &t, true));
    }

    #[test]
    fn two_class_types_are_judged_by_the_written_hierarchy() {
        let bases: HashMap<String, Vec<String>> = [
            ("JsonObject".to_string(), vec!["JsonElement".to_string()]),
            ("JsonReader".to_string(), vec!["Closeable".to_string()]),
        ]
        .into_iter()
        .collect();
        let t = tree(&bases);
        // Declared, and the parameter is a written base: yes.
        assert!(compatible("JsonObject", "JsonElement", &t, true));
        // Declared both, and no base relation written: no.
        assert!(!compatible("JsonElement", "JsonObject", &t, true));
        assert!(!compatible("JsonElement", "JsonReader", &t, true));
        // An in-tree type whose ancestry stays in the tree is not an
        // external `Reader`; one that reaches an external base may be.
        assert!(!compatible("JsonElement", "Reader", &t, true));
        assert!(compatible("JsonReader", "Reader", &t, true));
        // Nothing outside the tree extends a type inside it.
        assert!(!compatible("Collection", "JsonElement", &t, true));
        // Two external types: unknown, not refused.
        assert!(compatible("Collection", "Iterable", &t, true));
        // A lambda: never a closed type, never `Object`.
        assert!(!compatible("<lambda>", "Object", &t, true));
        assert!(!compatible("<lambda>", "String", &t, true));
        assert!(compatible("<lambda>", "Runnable", &t, true));
    }
}
