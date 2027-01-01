//! Cyclomatic complexity computation from tree-sitter parse trees.

use crate::parser::Language;

/// The node kinds cyclomatic complexity reads for ONE language.
///
/// Three lists that used to be three `match`es over the same languages. They
/// are one row now, so a language's decisions, callables and scopes are read
/// side by side.
struct NodeKinds {
    /// The language this row describes. Read only by the test that refuses a
    /// row not at its language's position.
    #[cfg_attr(not(test), allow(dead_code))]
    language: Language,
    /// Decision-point node kinds: each one found adds 1 to a function.
    decisions: &'static [&'static str],
    /// Node kinds that introduce a named callable entity.
    functions: &'static [&'static str],
    /// Node kinds that introduce an enclosing scope (class/impl/namespace).
    scopes: &'static [&'static str],
}

/// The decision points of JavaScript, TypeScript and TSX, which share a
/// grammar family and count the same constructs.
const JS_FAMILY_DECISIONS: &[&str] = &[
    "if_statement",
    "for_statement",
    "for_in_statement",
    "while_statement",
    "do_statement",
    "switch_case",
    "catch_clause",
    "ternary_expression",
    "binary_expression", // && and || counted separately
];

/// The named callables of JavaScript, TypeScript and TSX.
const JS_FAMILY_FUNCTIONS: &[&str] = &[
    "function_declaration",
    "generator_function_declaration",
    "method_definition",
    "arrow_function",
];

/// The enclosing scopes of JavaScript, TypeScript, TSX and ArkTS.
///
/// `struct_declaration` is ArkUI's component — an ArkTS screen — and is inert
/// for the other three, whose grammars never emit it. One list, because
/// `cyclomatic_scope_chain_equals_the_parser_scope_kinds` requires this set to
/// equal the parser's, and the parser has one list for the family.
/// `interface_declaration` and `type_alias_declaration` are TypeScript's other
/// two type declarations, and they hold declarations of their own: an
/// interface's `area(): number` is what a call to `s.area()` reaches.
const JS_FAMILY_SCOPES: &[&str] = &[
    "class_declaration",
    // `abstract class X {}` has a node of its own, and this list must equal the
    // parser's or metrics stop joining their entities in any file that has one.
    "abstract_class_declaration",
    "class",
    "struct_declaration",
    "interface_declaration",
    "type_alias_declaration",
];

/// The decision points of C and C++.
const C_FAMILY_DECISIONS: &[&str] = &[
    "if_statement",
    "for_statement",
    "while_statement",
    "do_statement",
    "case_statement",
    "catch_clause",
    "conditional_expression",
    "binary_expression", // && and ||
];

/// The named callables of C and C++.
const C_FAMILY_FUNCTIONS: &[&str] = &["function_definition"];

/// One row per built-in language, IN THE ORDER OF [`Language::ALL`]:
/// [`node_kinds`] indexes it by the language's position there.
const NODE_KINDS: &[NodeKinds] = &[
    NodeKinds {
        language: Language::Python,
        // `with_statement` is deliberately ABSENT: `with` acquires a resource,
        // it decides nothing — there is no alternate path, so counting it
        // inflated every context-manager-heavy function (McCabe counts
        // decisions, not statements).
        decisions: &[
            "if_statement",
            "elif_clause",
            "for_statement",
            "while_statement",
            "except_clause",
            "conditional_expression", // ternary
            "boolean_operator",       // and, or
            "list_comprehension",
            "set_comprehension",
            "dictionary_comprehension",
            "generator_expression",
        ],
        functions: &["function_definition"],
        scopes: &["class_definition"],
    },
    NodeKinds {
        language: Language::JavaScript,
        decisions: JS_FAMILY_DECISIONS,
        functions: JS_FAMILY_FUNCTIONS,
        scopes: JS_FAMILY_SCOPES,
    },
    NodeKinds {
        language: Language::TypeScript,
        decisions: JS_FAMILY_DECISIONS,
        functions: JS_FAMILY_FUNCTIONS,
        scopes: JS_FAMILY_SCOPES,
    },
    NodeKinds {
        language: Language::Tsx,
        decisions: JS_FAMILY_DECISIONS,
        functions: JS_FAMILY_FUNCTIONS,
        scopes: JS_FAMILY_SCOPES,
    },
    NodeKinds {
        language: Language::Rust,
        decisions: &[
            "if_expression",
            "if_let_expression",
            "for_expression",
            "while_expression",
            "while_let_expression",
            "loop_expression",
            "match_arm",
            "binary_expression", // && and ||
        ],
        functions: &["function_item"],
        scopes: &["impl_item", "trait_item"],
    },
    NodeKinds {
        language: Language::Go,
        // Go: like every other language here, the BRANCH nodes count — one per
        // `case` clause — and the switch/select CONTAINER does not (it decides
        // nothing by itself; JS `switch_case`, Java `switch_label`, Rust
        // `match_arm` follow the same rule). `default_case` is excluded: like an
        // `else`, it is the fall-through path, not an extra decision.
        decisions: &[
            "if_statement",
            "for_statement",
            "expression_case",    // each `case` in an expression switch
            "type_case",          // each `case` in a type switch
            "communication_case", // each `case` in a select
            "binary_expression",  // && and ||
        ],
        functions: &["function_declaration", "method_declaration"],
        scopes: &["type_spec"],
    },
    NodeKinds {
        language: Language::Java,
        decisions: &[
            "if_statement",
            "for_statement",
            "enhanced_for_statement",
            "while_statement",
            "do_statement",
            "switch_label",
            "catch_clause",
            "ternary_expression",
            "binary_expression", // && and ||
        ],
        functions: &[
            "method_declaration",
            "constructor_declaration",
            // `@interface Since { double value(); }`: a member of an
            // annotation type is a method, and the annotation type a scope.
            "annotation_type_element_declaration",
        ],
        scopes: &[
            "class_declaration",
            "interface_declaration",
            "enum_declaration",
            "record_declaration",
            "annotation_type_declaration",
        ],
    },
    NodeKinds {
        language: Language::CSharp,
        decisions: &[
            "if_statement",
            "for_statement",
            "for_each_statement",
            "while_statement",
            "do_statement",
            "switch_section",
            "catch_clause",
            "conditional_expression",
            "binary_expression", // && and ||
        ],
        functions: &[
            "method_declaration",
            "constructor_declaration",
            "local_function_statement",
        ],
        scopes: &[
            "class_declaration",
            "interface_declaration",
            "struct_declaration",
            "record_declaration",
        ],
    },
    NodeKinds {
        language: Language::C,
        decisions: C_FAMILY_DECISIONS,
        functions: C_FAMILY_FUNCTIONS,
        scopes: &[],
    },
    NodeKinds {
        language: Language::Cpp,
        decisions: C_FAMILY_DECISIONS,
        functions: C_FAMILY_FUNCTIONS,
        // Must denote the same set as `parser::cpp::SCOPE_KINDS` (enforced by
        // `cyclomatic_scope_chain_equals_the_parser_scope_kinds`): these keys
        // must equal the entity `qualified_name`s or the metrics join misses.
        scopes: &[
            "class_specifier",
            "struct_specifier",
            "union_specifier",
            "namespace_definition",
        ],
    },
    NodeKinds {
        language: Language::Ada,
        // Ada follows the same branch-not-container rule as Go/JS/Rust: each
        // `when … =>` alternative counts, the `case_statement` container does
        // NOT (listing both double-charged every Ada case). `when others =>`
        // is excluded as the fall-through path — see
        // [`is_fallthrough_alternative`].
        decisions: &[
            "if_statement",
            "elsif_statement_item",
            "case_statement_alternative",
            "loop_statement",
            "exception_handler",
            "and_then",
            "or_else",
        ],
        functions: &["subprogram_body"],
        scopes: &["package_body", "package_declaration"],
    },
    NodeKinds {
        language: Language::Kotlin,
        decisions: &[
            "if_expression",
            "when_entry",
            "for_statement",
            "while_statement",
            "do_while_statement",
            "catch_block",
            "elvis_expression",
            "conjunction_expression", // &&
            "disjunction_expression", // ||
        ],
        // A CONSTRUCTOR IS A FUNCTION, and Kotlin writes it with no name of
        // its own — it takes the class's, the way Java and C# spell theirs.
        functions: &["function_declaration", "secondary_constructor"],
        scopes: &[
            "class_declaration",
            "object_declaration",
            "secondary_constructor",
        ],
    },
    NodeKinds {
        language: Language::ArkTs,
        // The JavaScript family's decision points and functions, unchanged:
        // ArkTS adds no control flow of its own.
        decisions: JS_FAMILY_DECISIONS,
        functions: JS_FAMILY_FUNCTIONS,
        // Plus ArkUI's component. A `struct` holds `build()` and the
        // lifecycle methods, so it is the enclosing scope of an ArkTS page
        // exactly as a class is elsewhere — left out, every method of every
        // screen would be reported as a free function.
        scopes: JS_FAMILY_SCOPES,
    },
    NodeKinds {
        language: Language::Yaml,
        // YAML has no control flow; cyclomatic complexity is undefined for config files.
        decisions: &[],
        functions: &[],
        scopes: &[],
    },
    NodeKinds {
        language: Language::Php,
        decisions: &[
            "if_statement",
            "else_if_clause",
            "for_statement",
            "foreach_statement",
            "while_statement",
            "do_statement",
            "case_statement",
            "catch_clause",
            "conditional_expression",
            "match_conditional_expression",
            "binary_expression", // &&, ||, and, or
        ],
        functions: &["function_definition", "method_declaration"],
        scopes: &[
            "class_declaration",
            "interface_declaration",
            "trait_declaration",
            "enum_declaration",
        ],
    },
];

/// The row of a language a module registered: its module counts its own
/// complexity, so the engine's walk finds nothing to measure.
const NO_NODE_KINDS: NodeKinds = NodeKinds {
    language: Language::Yaml,
    decisions: &[],
    functions: &[],
    scopes: &[],
};

/// This language's row of [`NODE_KINDS`].
fn node_kinds(language: Language) -> &'static NodeKinds {
    language
        .built_in_position()
        .map_or(&NO_NODE_KINDS, |i| &NODE_KINDS[i])
}

/// Decision-point node kinds per language.
fn decision_node_kinds(language: Language) -> &'static [&'static str] {
    node_kinds(language).decisions
}

/// Node kinds that introduce a named callable entity, per language. Shared by
/// `compute_all_cyclomatic` (what to measure) and `compute_cyclomatic` (where to
/// PRUNE — a nested named callable's decisions belong to it, not to its parent).
/// Single source of truth so the "what is a function" definition cannot drift
/// between measuring and pruning.
fn function_node_kinds(language: Language) -> &'static [&'static str] {
    node_kinds(language).functions
}

/// Node kinds that introduce an enclosing scope (class/impl/namespace) used to
/// qualify a function's name. Paired with [`function_node_kinds`].
fn scope_node_kinds(language: Language) -> &'static [&'static str] {
    node_kinds(language).scopes
}

/// The operators that make a `binary_expression` / `boolean_operator` a
/// short-circuit decision: `&&`/`||` in the C family, `and`/`or` in Python.
const SHORT_CIRCUIT_OPERATORS: &[&str] = &["&&", "||", "and", "or"];

/// Compute cyclomatic complexity for a given function subtree.
///
/// Uses the simplified formula: complexity = 1 + (number of decision points).
///
/// A nested **named** callable (a separate entity, measured on its own) is
/// PRUNED: its decision points count toward it, not toward this parent —
/// otherwise a function's complexity absorbs every nested function's, and each
/// nesting level re-walks the nested bodies (O(depth) redundant work). Anonymous
/// callables with no name are NOT pruned (they aren't measured separately, so
/// their decisions stay with the enclosing named function, as before).
///
/// Iterative DFS with an explicit stack (no recursion — matches `walk_tree`'s
/// anti-stack-overflow property on deep trees).
pub fn compute_cyclomatic(node: tree_sitter::Node, source: &str, language: Language) -> u32 {
    cyclomatic_pruning(node, source, language, &std::collections::HashMap::new())
}

/// [`compute_cyclomatic`], pruning as well each ANONYMOUS callable that is an
/// entity of its own — `measured` holds their node ids — whose decisions are
/// its own.
fn cyclomatic_pruning(
    node: tree_sitter::Node,
    source: &str,
    language: Language,
    measured: &std::collections::HashMap<usize, String>,
) -> u32 {
    let kinds = decision_node_kinds(language);
    let fn_kinds = function_node_kinds(language);
    let mut count: u32 = 1; // base complexity

    // Seed the stack with the root's children; the root itself is the function
    // being measured, so we never prune it.
    let mut stack: Vec<tree_sitter::Node> = Vec::new();
    push_children(&mut stack, node);

    while let Some(n) = stack.pop() {
        // Prune a nested named callable — it is measured as its own entity —
        // and an anonymous one that is an entity too.
        if is_nested_named_callable(n, fn_kinds, source, language) || measured.contains_key(&n.id())
        {
            continue;
        }
        if is_decision_point(n, kinds, source) {
            count += 1;
        }
        push_children(&mut stack, n);
    }

    count
}

/// The cyclomatic complexity of one callable, for a language a module defines:
/// 1, plus one for each node of a `decisions` kind under `node`, not counting
/// those inside a nested node of a `nested_callables` kind, which is measured
/// on its own.
///
/// A `binary_expression` or `boolean_operator` counts only when its `operator`
/// is `&&`, `||`, `and` or `or`, as for the built-in languages.
pub fn count_decisions(
    node: tree_sitter::Node,
    source: &str,
    decisions: &[&str],
    nested_callables: &[&str],
) -> u32 {
    let mut stack: Vec<tree_sitter::Node> = Vec::new();
    push_children(&mut stack, node);
    count_decisions_in_nodes(stack, source, decisions, nested_callables)
}

/// Cyclomatic complexity of one callable whose body is a sequence of
/// sibling nodes rather than a single grammar subtree (e.g. paragraphs
/// in a flat COBOL PROCEDURE DIVISION). Counts root statements as well as
/// descendants, with one base complexity for the entire body. Pass
/// disjoint body nodes; nested callables are still pruned by the engine.
pub fn count_decisions_in_nodes<'tree>(
    nodes: impl IntoIterator<Item = tree_sitter::Node<'tree>>,
    source: &str,
    decisions: &[&str],
    nested_callables: &[&str],
) -> u32 {
    let mut count: u32 = 1;
    let mut stack: Vec<_> = nodes.into_iter().collect();
    while let Some(n) = stack.pop() {
        if nested_callables.contains(&n.kind()) {
            continue;
        }
        if is_decision_point(n, decisions, source) {
            count += 1;
        }
        push_children(&mut stack, n);
    }
    count
}

/// Push every child of `node` onto the DFS stack.
fn push_children<'tree>(stack: &mut Vec<tree_sitter::Node<'tree>>, node: tree_sitter::Node<'tree>) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        stack.push(child);
    }
}

/// True when `n` is a callable with a name: a separate entity, measured on its
/// own, whose decisions must not be charged to the function containing it.
fn is_nested_named_callable(
    n: tree_sitter::Node,
    fn_kinds: &[&str],
    source: &str,
    language: Language,
) -> bool {
    fn_kinds.contains(&n.kind()) && cyclomatic_fn_name(n, source, language).is_some()
}

/// Does `n` add one decision point?
///
/// A `binary_expression` / `boolean_operator` counts only for a short-circuit
/// operator; its operands are still descended into by the caller, so a nested
/// `&&`/`||` counts too. Any other listed kind counts unless it is the
/// fall-through alternative of a multi-way branch.
fn is_decision_point(n: tree_sitter::Node, kinds: &[&str], source: &str) -> bool {
    let kind = n.kind();
    if kind == "binary_expression" || kind == "boolean_operator" {
        return is_short_circuit(n, source);
    }
    kinds.contains(&kind) && !is_fallthrough_alternative(n, source)
}

/// True when the node's `operator` field is `&&`, `||`, `and` or `or`.
fn is_short_circuit(n: tree_sitter::Node, source: &str) -> bool {
    n.child_by_field_name("operator")
        .is_some_and(|op_node| SHORT_CIRCUIT_OPERATORS.contains(&&source[op_node.byte_range()]))
}

/// True when `n` is the FALL-THROUGH alternative of a multi-way branch — the
/// path taken when no decision matches (`default:`, `when others =>`, Kotlin
/// `else ->`). Like an `else`, it adds no decision point (the stated rule in
/// [`decision_node_kinds`]' Go comment). Go and JS/TS enforce this
/// STRUCTURALLY (`default_case` / `switch_default` are distinct node kinds,
/// simply not listed); the grammars below reuse the branch kind for the
/// fall-through, so without this check every such switch/case/when counted
/// one decision too many.
fn is_fallthrough_alternative(n: tree_sitter::Node, source: &str) -> bool {
    match n.kind() {
        // Java: `default:` / `default ->` is a `switch_label` with no child.
        "switch_label" => n.named_child_count() == 0,
        // C / C++: `default:` is a `case_statement` with no `value` field.
        // (Ada's container of the same kind is not a decision node at all,
        // so it never reaches this check.)
        "case_statement" => n.child_by_field_name("value").is_none(),
        // C#: a `switch_section` opening with `default:` has no pattern.
        "switch_section" => source[n.byte_range()].trim_start().starts_with("default"),
        // Kotlin: `else ->` is a `when_entry` without a `condition` field.
        "when_entry" => n.child_by_field_name("condition").is_none(),
        // Ada: `when others =>` — the whole choice list is the bare keyword.
        "case_statement_alternative" => {
            let mut cur = n.walk();
            let list = n
                .named_children(&mut cur)
                .find(|c| c.kind() == "discrete_choice_list");
            list.is_some_and(|list| source[list.byte_range()].trim() == "others")
        }
        _ => false,
    }
}

/// Compute cyclomatic complexity for all function entities in a parse tree.
///
/// Returns a map from fully-qualified entity name to complexity.
pub fn compute_all_cyclomatic(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    language: Language,
) -> std::collections::HashMap<String, u32> {
    compute_all_cyclomatic_with(tree, source, file_path, language, &[])
}

/// One anonymous entity of a file, as the cyclomatic pass finds it: the
/// lines it spans and its qualified name.
pub(crate) type AnonymousSpan<'e> = (u32, u32, &'e str);

/// The node kinds an anonymous callable is written as, in every grammar:
/// a lambda, an arrow function, a function expression, a closure.
const ANONYMOUS_CALLABLES: &[&str] = &[
    "lambda",
    "lambda_expression",
    "lambda_literal",
    "arrow_function",
    "function_expression",
    "function",
    "generator_function",
    "closure_expression",
    "anonymous_function",
    "anonymous_function_creation_expression",
    "anonymous_method_expression",
    "func_literal",
    // Kotlin's `init {}`, the entity `C::<init#1>`.
    "anonymous_initializer",
];

/// The anonymous callables of a tree that are ENTITIES, by node id: each node
/// of an anonymous kind whose lines are an anonymous entity's.
///
/// Python's `key=lambda r: r.a if r.b else r.c` is the entity
/// `C::sort::<lambda1>`, and its `if` was charged to `sort`: each
/// anonymous entity has its own complexity, taken out of its parent's.
///
/// SEVERAL ON ONE LINE are told apart by where each is written, read in
/// source order: `f(lambda a: g(lambda b: …), lambda c: c)` holds
/// `f::<closure#1>`, inside it `f::<closure#1>::<closure#1>`, then
/// `f::<closure#2>`. A node takes the entity whose parent is the anonymous
/// one around it, else the lowest-numbered one whose parent is a named
/// function — Python numbers its lambdas through the file, flat under the
/// function. Assigned by a sort of the names instead, `b` took
/// `<closure#2>`.
fn anonymous_nodes(
    tree: &tree_sitter::Tree,
    (source, language): (&str, Language),
    anonymous: &[AnonymousSpan<'_>],
) -> std::collections::HashMap<usize, String> {
    let mut by_span: std::collections::HashMap<(u32, u32), Vec<&str>> =
        std::collections::HashMap::new();
    for (from, to, qn) in anonymous {
        by_span.entry((*from, *to)).or_default().push(qn);
    }
    let mut found = std::collections::HashMap::new();
    if by_span.is_empty() {
        return found;
    }
    let fn_kinds = function_node_kinds(language);
    // PRE-ORDER, each node with the anonymous entity around it.
    let mut stack: Vec<(tree_sitter::Node, Option<String>)> = vec![(tree.root_node(), None)];
    while let Some((node, around)) = stack.pop() {
        let mut inside = around.clone();
        // NAMED NODES ONLY: the keyword of `lambda r: …` is a node of kind
        // `lambda` too, inside the expression of that kind.
        if node.is_named() && may_take_an_anonymous_name(node, source, fn_kinds, language) {
            let span = (
                node.start_position().row as u32 + 1,
                node.end_position().row as u32 + 1,
            );
            if let Some(queue) = by_span.get_mut(&span) {
                let init = node.kind() == "anonymous_initializer";
                if let Some(at) = the_one_written_here(queue, around.as_deref(), init) {
                    let qn = queue.remove(at).to_string();
                    found.insert(node.id(), qn.clone());
                    inside = Some(qn);
                }
            }
        }
        let mut cursor = node.walk();
        let children: Vec<tree_sitter::Node> = node.children(&mut cursor).collect();
        stack.extend(
            children
                .into_iter()
                .rev()
                .map(|child| (child, inside.clone())),
        );
    }
    found
}

/// Whether a node of `kind` may be an anonymous entity: a kind of
/// [`ANONYMOUS_CALLABLES`], or of the language's functions.
///
/// A NAMED FUNCTION TAKES NO ANONYMOUS NAME in Go, Rust, C++ and Python,
/// which write every anonymous callable as one of those kinds. C++'s one-line
/// `void one() { auto k = [] { if (true) {} }; }` spans the line its lambda
/// does, and the function, met first, took `one::<closure#1>` and the
/// lambda's `if` with it; Python's
/// `def f(x): return lambda: 1 if x else 2` did the same with `f::<lambda1>`.
/// The other languages keep the match their reports were measured with.
///
/// AND A JAVASCRIPT CALLABLE A NAME IS BOUND TO TAKES NONE: OpenHarmony
/// photos' minified `hvigor/hvigor-wrapper.js` holds a named arrow and a
/// callback on one line, and the arrow, met first, took the callback's name
/// with the arrow's own decisions.
fn may_take_an_anonymous_name(
    node: tree_sitter::Node,
    source: &str,
    fn_kinds: &[&str],
    language: Language,
) -> bool {
    let kind = node.kind();
    let javascript = matches!(
        language,
        Language::JavaScript | Language::TypeScript | Language::Tsx | Language::ArkTs
    );
    if javascript {
        return ANONYMOUS_CALLABLES.contains(&kind)
            && crate::parser::expression_callable_name(node, source).is_none();
    }
    let anonymous_by_kind_alone = matches!(
        language,
        Language::Go | Language::Rust | Language::Cpp | Language::Python
    );
    ANONYMOUS_CALLABLES.contains(&kind) || (!anonymous_by_kind_alone && fn_kinds.contains(&kind))
}

/// Of the anonymous entities left on a node's lines, the one written there:
/// see [`anonymous_nodes`]. A RANK IS COMPARED WITHIN ITS KIND: Kotlin's
/// `val b2 = { x -> if (x) 1 else 2 }; init { helper() }` holds `<closure#2>`
/// and `<init#1>` on one line, and the lambda took the block's name, the
/// lower rank, with its `if`. An `init {}` node (`init`) takes an `<init#N>`,
/// any other node anything else.
fn the_one_written_here(queue: &[&str], around: Option<&str>, init: bool) -> Option<usize> {
    /// The scope a qualified name is declared in.
    fn parent(qn: &str) -> &str {
        qn.rsplit_once("::").map_or("", |(p, _)| p)
    }
    let rank = |qn: &str| {
        let leaf = qn.rsplit("::").next().unwrap_or(qn);
        let inner = leaf.trim_end_matches('>');
        let digits = inner.len() - inner.trim_end_matches(|c: char| c.is_ascii_digit()).len();
        inner[inner.len() - digits..]
            .parse::<u32>()
            .unwrap_or(u32::MAX)
    };
    let named_parent = |qn: &str| {
        let up = parent(qn);
        !crate::synthetic::is_anonymous_name(up.rsplit("::").next().unwrap_or(up))
    };
    let pick = |keep: &dyn Fn(&str) -> bool| {
        queue
            .iter()
            .enumerate()
            .filter(|(_, qn)| keep(qn) && an_init_block(qn) == init)
            .min_by_key(|(_, qn)| rank(qn))
            .map(|(at, _)| at)
    };
    around
        .and_then(|around| pick(&|qn| parent(qn) == around))
        .or_else(|| pick(&|qn| named_parent(qn)))
}

/// Whether an anonymous entity is a Kotlin `init {}` block, `C::<init#1>`.
fn an_init_block(qn: &str) -> bool {
    qn.rsplit("::")
        .next()
        .is_some_and(|leaf| leaf.starts_with("<init#"))
}

/// [`compute_all_cyclomatic`], measuring each anonymous entity of the file
/// on its own and out of its parent: for every parent,
/// `CC(before) = CC(after) + Σ (CC(closure) − 1)` over the closures it
/// holds directly.
pub(crate) fn compute_all_cyclomatic_with(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    language: Language,
    anonymous: &[AnonymousSpan<'_>],
) -> std::collections::HashMap<String, u32> {
    use crate::parser::{qualified_name, walk_tree_scoped, ScopeTracker};
    let mut result = std::collections::HashMap::new();
    let measured = anonymous_nodes(tree, (source, language), anonymous);

    // Shared definitions (see `function_node_kinds` / `scope_node_kinds`) so
    // "what is a function" is identical here and in the pruning done by
    // `compute_cyclomatic`. YAML yields empty slices → no functions matched.
    let function_kinds = function_node_kinds(language);
    let scope_kinds = scope_node_kinds(language);
    // The scope chain must include enclosing FUNCTIONS too, matching the entity
    // extractors' `SCOPE_KINDS` (classes + functions) — otherwise these
    // cyclomatic keys would not equal `entity.qualified_name` and the
    // metrics-by-entity join would miss on nested functions.
    let chain_kinds: Vec<&str> = scope_kinds
        .iter()
        .chain(function_kinds.iter())
        .copied()
        .collect();

    // The scope chain is carried by the walk: climbing the parents of every
    // function costs the depth twice over, as `Node::parent` descends from
    // the root each time. No function kinds: only the chain is read here.
    let mut scopes = ScopeTracker::new(source, file_path, &[], "name", &chain_kinds);
    walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
        if function_kinds.contains(&node.kind()) {
            if let Some(name) = cyclomatic_fn_name(node, source, language) {
                // Ada scoping mirrors the entity extractor exactly: the
                // INNERMOST enclosing package name via the same helper
                // (`package_body` has no `name` field, so the generic
                // field-based chain walk cannot see it and the key would
                // never equal the entity's `qualified_name`).
                let scope = match language {
                    Language::Ada => ada_scope(node, source),
                    // A GO METHOD IS NAMED BY ITS RECEIVER, as its entity is:
                    // cobra's `func (c *Command) Find(…)` is `Command::Find`,
                    // and keyed `Find` its complexity never reached it — all
                    // 169 of cobra's methods read 1.
                    Language::Go => crate::parser::receiver_scope_name(node, source)
                        .map(str::to_string)
                        .or_else(|| scopes.enclosing_scope(node)),
                    _ => scopes.enclosing_scope(node),
                };
                let qname = qualified_name(file_path, scope.as_deref(), &name);
                let complexity = cyclomatic_pruning(node, source, language, &measured);
                result.insert(qname, complexity);
            }
        }
        if let Some(qname) = measured.get(&node.id()) {
            result.insert(
                qname.clone(),
                cyclomatic_pruning(node, source, language, &measured),
            );
        }
    });

    result
}

/// Language-aware function-name extractor for the cyclomatic / hotspot map.
///
/// Most grammars expose a function's name via the `name` field, but three do
/// not — and a bare `node.child_by_field_name("name")` SILENTLY drops them:
///
/// * **C / C++ `function_definition`** — the name nests inside the `declarator`
///   field (`function_declarator` → … → `identifier` / `field_identifier`,
///   possibly through `pointer_declarator` / `reference_declarator` /
///   `qualified_identifier`). Mirrors the entity parsers' own
///   `function_name` + `extract_declarator_name` (`parser::c_lang` /
///   `parser::cpp`).
/// * **Kotlin `function_declaration`** — older `kotlin-ng` builds expose the
///   name positionally as a `simple_identifier` (or `identifier`) child rather
///   than via a `name` field. We try the `name` field first (mirroring
///   `parser::kotlin::extract_entities`) and fall back to the positional child.
///
/// Best-effort: returns `None` when no name is found, so the caller skips the
/// function exactly as before — never panics.
fn cyclomatic_fn_name(node: tree_sitter::Node, source: &str, language: Language) -> Option<String> {
    match language {
        Language::C | Language::Cpp => {
            let declarator = node.child_by_field_name("declarator")?;
            let name_node = c_family_declarator_name(declarator)?;
            let text = &source[name_node.byte_range()];
            if name_node.kind() == "qualified_identifier" {
                // Normalize `Foo :: bar` → `Foo::bar` (trim each segment) so
                // the key equals the entity extractor's `scope::name` join
                // byte-for-byte regardless of source spacing.
                Some(
                    text.split("::")
                        .map(str::trim)
                        .collect::<Vec<_>>()
                        .join("::"),
                )
            } else {
                Some(text.to_string())
            }
        }
        // Ada `subprogram_body` has NO `name` field of its own — the name is
        // the first identifier of the inner `procedure_specification` /
        // `function_specification` (mirrors `parser::ada::spec_name`). The
        // bare `name`-field lookup returned `None` for EVERY Ada subprogram,
        // so no Ada function was ever measured (no key, no hotspot join).
        Language::Ada => {
            let mut cur = node.walk();
            let spec = node.named_children(&mut cur).find(|c| {
                matches!(
                    c.kind(),
                    "procedure_specification" | "function_specification"
                )
            })?;
            crate::parser::ada::spec_name_and_unit(spec, source).map(|(name, _)| name)
        }
        Language::Kotlin => {
            if let Some(name_node) = node.child_by_field_name("name") {
                return Some(source[name_node.byte_range()].to_string());
            }
            // kotlin-ng exposes the function name positionally.
            //
            // UNREACHABLE with the kotlin-ng version pinned in Cargo.toml: the
            // `name` field above resolves for every shape measured — plain, in
            // a class, with modifiers, extension, operator, generic (see
            // `a_kotlin_function_is_named_in_every_shape_the_grammar_offers`).
            // Kept as the guard for a grammar bump that removes the field, so
            // `cargo mutants` reports four permanent survivors here. They are
            // the price of the guard, not a gap in the tests: the test above
            // pins the OUTCOME, which is what a bump would break.
            let mut cur = node.walk();
            let found = node
                .named_children(&mut cur)
                .find(|c| c.kind() == "simple_identifier" || c.kind() == "identifier");
            found.map(|c| source[c.byte_range()].to_string())
        }
        _ => node
            .child_by_field_name("name")
            .map(|name_node| source[name_node.byte_range()].to_string()),
    }
}

/// Recursively unwrap a C/C++ `declarator` to the node naming the function.
/// Mirrors `parser::c_lang::extract_declarator_name` /
/// `parser::cpp::extract_declarator_name` — with ONE deliberate difference:
/// a C++ `qualified_identifier` (`Foo::bar` on an out-of-line definition) is
/// returned WHOLE, not unwrapped to the bare leaf. The entity extractor files
/// that method under scope `…::Foo` + name `bar`; since `qualified_name` joins
/// everything with `::`, using the qualified text as the name here yields the
/// byte-identical key (`file::…::Foo::bar`), keeping the metrics-by-entity
/// join exact for out-of-line members.
fn c_family_declarator_name<'a>(node: tree_sitter::Node<'a>) -> Option<tree_sitter::Node<'a>> {
    // Iterative unwrap — deeply-nested declarators would otherwise recurse.
    let mut cur = node;
    loop {
        let kind = cur.kind();
        if kind == "identifier"
            || kind == "field_identifier"
            || kind == "type_identifier"
            || kind == "qualified_identifier"
        {
            return Some(cur);
        }
        {
            let inner = cur.child_by_field_name("declarator")?;
            cur = inner
        }
    }
}

/// The scope the Ada entity extractor files a subprogram under, so the two
/// keys agree: the package around it, else the unit its dotted name writes.
fn ada_scope(node: tree_sitter::Node, source: &str) -> Option<String> {
    let mut cur = node.walk();
    let spec = node.named_children(&mut cur).find(|c| {
        matches!(
            c.kind(),
            "procedure_specification" | "function_specification"
        )
    });
    match spec {
        Some(spec) => crate::parser::ada::subprogram_scope(node, spec, source),
        None => crate::parser::ada::find_enclosing_package_name(node, source),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nested anonymous entities on one line take their own names: the
    /// closure inside the first closure is `<closure#1>::<closure#1>`, and
    /// the second closure of `f` is `<closure#2>`.
    #[test]
    fn nested_anonymous_entities_on_one_line_take_their_own_names() {
        let source = "def f(a):\n    return h(lambda x: g(lambda y: y or a), lambda z: z)\n";
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(source, None).unwrap();
        let anonymous = [
            (2, 2, "s.py::f::<closure#1>"),
            (2, 2, "s.py::f::<closure#1>::<closure#1>"),
            (2, 2, "s.py::f::<closure#2>"),
        ];
        let cc = compute_all_cyclomatic_with(&tree, source, "s.py", Language::Python, &anonymous);
        assert_eq!(cc["s.py::f::<closure#1>"], 1);
        assert_eq!(cc["s.py::f::<closure#1>::<closure#1>"], 2);
        assert_eq!(cc["s.py::f::<closure#2>"], 1);
    }

    /// As an identity: what an anonymous
    /// entity takes out of its parent is its own complexity less its base,
    /// `CC(parent before) = CC(parent after) + Σ (CC(closure) − 1)`, a lambda
    /// inside a lambda counted once, by the one holding it.
    #[test]
    fn an_anonymous_entity_takes_its_decisions_out_of_its_parent() {
        let source = "def sort(xs, a):\n    if a:\n        pass\n    key = lambda r: r if r else (lambda s: s or a)(r)\n    return sorted(xs, key=key)\n";
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(source, None).unwrap();
        let before = compute_all_cyclomatic(&tree, source, "s.py", Language::Python);
        let anonymous = [
            (4, 4, "s.py::sort::<lambda1>"),
            (4, 4, "s.py::sort::<lambda1>::<lambda1>"),
        ];
        let after =
            compute_all_cyclomatic_with(&tree, source, "s.py", Language::Python, &anonymous);
        let outer = after["s.py::sort::<lambda1>"];
        let inner = after["s.py::sort::<lambda1>::<lambda1>"];
        // 1 + the conditional expression; 1 + the `or`.
        assert_eq!((outer, inner), (2, 2));
        assert_eq!(
            before["s.py::sort"],
            after["s.py::sort"] + (outer - 1) + (inner - 1)
        );
        assert_eq!(after["s.py::sort"], 2);
    }

    // A row out of place would hand a language another language's lists and
    // still compile: one row per built-in language, each at its position.
    #[test]
    fn every_row_sits_at_its_languages_position() {
        assert_eq!(NODE_KINDS.len(), Language::ALL.len());
        for (i, row) in NODE_KINDS.iter().enumerate() {
            assert_eq!(row.language, Language::ALL[i]);
        }
    }

    #[test]
    fn count_decisions_counts_the_kinds_it_is_given_and_skips_nested_callables() {
        let source = "def f(a, b):\n    if a and b:\n        pass\n    def g():\n        if a:\n            pass\n";
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(source, None).unwrap();
        let f = tree.root_node().child(0).unwrap();
        let counted = count_decisions(f, source, &["if_statement"], &["function_definition"]);
        // 1, the `if`, the `and`; `g`'s `if` is g's.
        assert_eq!(counted, 3);
    }

    #[test]
    fn count_decisions_in_nodes_counts_sibling_statement_roots_once() {
        let source = "if a and b:\n    pass\nif c:\n    pass\ndef g():\n    if d:\n        pass\n";
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(source, None).unwrap();
        let root = tree.root_node();
        let mut cursor = root.walk();
        let body = root.named_children(&mut cursor).collect::<Vec<_>>();
        assert_eq!(
            count_decisions_in_nodes(body, source, &["if_statement"], &["function_definition"]),
            4
        );
    }

    /// The metrics-by-entity JOIN is by `qualified_name`, and that name is built
    /// from a scope chain — by the PARSER for entities, and by
    /// `compute_all_cyclomatic` for metrics. Those are two independent lists.
    /// If they drift, the join silently misses: the metric is computed, attaches
    /// to nothing, and the entity reports the default complexity forever. No
    /// test fails, no error is logged.
    ///
    /// A comment saying "keep in sync" does not prevent that. This does: for
    /// every language, the cyclomatic chain must EQUAL the parser's
    /// `SCOPE_KINDS` as a set.
    #[test]
    fn cyclomatic_scope_chain_equals_the_parser_scope_kinds() {
        use crate::parser::{
            cpp, csharp, go, java, javascript, kotlin, php, python, rust_lang, typescript,
        };
        use std::collections::BTreeSet;

        // Languages whose entity extractor declares a scope chain. C / Ada /
        // YAML have none (no nesting that qualifies a name), so there is nothing
        // to keep in sync for them.
        let cases: &[(Language, &[&str])] = &[
            (Language::Python, python::SCOPE_KINDS),
            (Language::JavaScript, javascript::SCOPE_KINDS),
            (Language::TypeScript, typescript::SCOPE_KINDS),
            (Language::Tsx, typescript::SCOPE_KINDS),
            (Language::ArkTs, typescript::SCOPE_KINDS),
            (Language::Rust, rust_lang::SCOPE_KINDS),
            (Language::Go, go::SCOPE_KINDS),
            (Language::Java, java::SCOPE_KINDS),
            (Language::CSharp, csharp::SCOPE_KINDS),
            (Language::Cpp, cpp::SCOPE_KINDS),
            (Language::Kotlin, kotlin::SCOPE_KINDS),
            (Language::Php, php::SCOPE_KINDS),
        ];

        // The languages whose extractor declares NO scope chain: nothing
        // nests, so nothing qualifies a name and there is nothing to keep in
        // sync. Named, rather than left out, so the next language cannot be
        // absent from both lists by accident.
        const NO_SCOPE_CHAIN: &[Language] = &[Language::C, Language::Ada, Language::Yaml];

        // `cases` is written by hand, so on its own it guards only the
        // languages somebody remembered. This is what makes it complete: every
        // language the parser accepts is in one list or the other. Without it,
        // adding a language and forgetting this test leaves its metrics
        // unjoined to its entities — which is silent, and is the failure this
        // whole test exists to prevent.
        for &language in Language::ALL {
            let covered =
                cases.iter().any(|(l, _)| *l == language) || NO_SCOPE_CHAIN.contains(&language);
            assert!(
                covered,
                "{language:?} is in neither list. Add it to `cases` with its \
                 parser's SCOPE_KINDS, or to NO_SCOPE_CHAIN if its extractor \
                 declares none — silence here means its cyclomatic scores join \
                 no entity and every one of them reports the default forever."
            );
        }

        for (language, parser_kinds) in cases {
            let metric_chain: BTreeSet<&str> = scope_node_kinds(*language)
                .iter()
                .chain(function_node_kinds(*language).iter())
                .copied()
                .collect();
            let parser_chain: BTreeSet<&str> = parser_kinds.iter().copied().collect();
            assert_eq!(
                metric_chain,
                parser_chain,
                "{language:?}: the cyclomatic scope chain and the parser's SCOPE_KINDS \
                 must be the SAME set, or metrics silently fail to join their entities.\n  \
                 only in metrics: {:?}\n  only in parser:  {:?}",
                metric_chain.difference(&parser_chain).collect::<Vec<_>>(),
                parser_chain.difference(&metric_chain).collect::<Vec<_>>(),
            );
        }
    }

    fn go_complexity(src: &str, fn_name: &str) -> u32 {
        let mut p = tree_sitter::Parser::new();
        p.set_language(&tree_sitter_go::LANGUAGE.into()).unwrap();
        let tree = p.parse(src, None).unwrap();
        let all = compute_all_cyclomatic(&tree, src, "m.go", Language::Go);
        *all.iter()
            .find(|(k, _)| k.ends_with(&format!("::{fn_name}")))
            .unwrap_or_else(|| panic!("function {fn_name} not measured: {all:?}"))
            .1
    }

    fn complexity_of(src: &str, lang: Language, ts: tree_sitter::Language, suffix: &str) -> u32 {
        let mut p = tree_sitter::Parser::new();
        p.set_language(&ts).unwrap();
        let tree = p.parse(src, None).unwrap();
        let all = compute_all_cyclomatic(&tree, src, "m", lang);
        *all.iter()
            .find(|(k, _)| k.ends_with(suffix))
            .unwrap_or_else(|| panic!("nothing measured for {suffix}: {all:?}"))
            .1
    }

    #[test]
    fn only_a_nested_callable_is_pruned_not_anything_that_has_a_name() {
        // The prune is `is a function kind AND has a name`. Loosened to OR,
        // every named node — a nested class, a type declaration — takes its
        // decisions out of the enclosing function's score, and the number
        // silently drops for exactly the code that is hardest to review.
        let src = "\
def outer(a):
    class Inner:
        x = 1 if a else 2
    return 0
";
        assert_eq!(
            complexity_of(
                src,
                Language::Python,
                tree_sitter_python::LANGUAGE.into(),
                "::outer"
            ),
            2,
            "a ternary inside a nested class belongs to the enclosing function"
        );
    }

    #[test]
    fn both_boolean_operators_count_in_every_language_that_has_them() {
        // The operator test is a chain of four equalities. Break any one and a
        // whole family of expressions stops counting — `||` in the C family,
        // `or` in Python — while the other half keeps working, so the suite
        // still looks green.
        let go_or = "package m\nfunc f(a, b bool) bool { return a || b }\n";
        assert_eq!(go_complexity(go_or, "f"), 2, "Go `||` was not counted");
        let go_and = "package m\nfunc f(a, b bool) bool { return a && b }\n";
        assert_eq!(go_complexity(go_and, "f"), 2, "Go `&&` was not counted");

        let py = |body: &str| format!("def f(a, b):\n    return {body}\n");
        for (op, label) in [("a or b", "or"), ("a and b", "and")] {
            assert_eq!(
                complexity_of(
                    &py(op),
                    Language::Python,
                    tree_sitter_python::LANGUAGE.into(),
                    "::f"
                ),
                2,
                "Python `{label}` was not counted"
            );
        }
        // And a non-boolean operator still counts for nothing.
        assert_eq!(
            complexity_of(
                &py("a + b"),
                Language::Python,
                tree_sitter_python::LANGUAGE.into(),
                "::f"
            ),
            1
        );
    }

    fn cpp_keys(src: &str) -> std::collections::HashMap<String, u32> {
        let mut p = tree_sitter::Parser::new();
        p.set_language(&tree_sitter_cpp::LANGUAGE.into()).unwrap();
        let tree = p.parse(src, None).unwrap();
        compute_all_cyclomatic(&tree, src, "m.cpp", Language::Cpp)
    }

    #[test]
    fn a_cpp_method_defined_inside_its_class_is_named_and_measured() {
        // The declarator unwrap accepts four naming kinds. An inline method
        // reaches it as a `field_identifier` — the most common shape in C++ —
        // and it is the ONLY one of the four that no other test here produces.
        // Break that arm and every inline method loses its complexity, while
        // free functions keep theirs and the suite stays green.
        let all = cpp_keys("struct Foo { void bar(int a) { if (a > 0) { return; } } };");
        assert_eq!(all.get("m.cpp::Foo::bar"), Some(&2), "{all:?}");
    }

    #[test]
    fn a_cpp_qualified_name_is_normalised_whatever_the_spacing() {
        // `void Foo :: bar()` is legal C++. The key must come out identical to
        // the unspaced form, because it is joined BY STRING to the entity the
        // extractor produced — which never carries those spaces.
        let spaced = cpp_keys(
            "struct Foo { void bar(int a); };\nvoid Foo :: bar(int a) { if (a > 0) { return; } }",
        );
        let tight = cpp_keys(
            "struct Foo { void bar(int a); };\nvoid Foo::bar(int a) { if (a > 0) { return; } }",
        );
        assert_eq!(
            spaced.keys().collect::<Vec<_>>(),
            tight.keys().collect::<Vec<_>>()
        );
        assert_eq!(spaced.get("m.cpp::Foo::bar"), Some(&2), "{spaced:?}");
    }

    #[test]
    fn a_kotlin_function_is_named_in_every_shape_the_grammar_offers() {
        // The Kotlin arm carries a positional fallback for grammar versions
        // that expose no `name` field. With the pinned kotlin-ng that fallback
        // is unreachable — every shape below resolves through the field — so
        // this test pins the OUTCOME rather than the path: a grammar bump that
        // removed the field would fail here, which is when the fallback earns
        // its place again.
        for (label, src, key) in [
            (
                "plain",
                "fun f(a: Int): Int { if (a>0) return 1\n return 0 }",
                "m::f",
            ),
            (
                "in a class",
                "class C { fun f(a: Int): Int { if (a>0) return 1\n return 0 } }",
                "m::C::f",
            ),
            (
                "with modifiers",
                "private inline fun f(a: Int): Int { if (a>0) return 1\n return 0 }",
                "m::f",
            ),
            (
                "extension",
                "fun Int.ext(a: Int): Int { if (a>0) return 1\n return 0 }",
                "m::ext",
            ),
        ] {
            let mut p = tree_sitter::Parser::new();
            p.set_language(&tree_sitter_kotlin_ng::LANGUAGE.into())
                .unwrap();
            let tree = p.parse(src, None).unwrap();
            let all = compute_all_cyclomatic(&tree, src, "m", Language::Kotlin);
            assert_eq!(all.get(key), Some(&2), "{label}: {all:?}");
        }
    }

    #[test]
    fn a_cpp_method_defined_out_of_line_keys_on_its_qualified_name() {
        // The metric map is joined to entities BY KEY. An out-of-line
        // `void Foo::bar()` must produce `…::Foo::bar`, byte-identical to the
        // extractor's `scope::name` join — otherwise the complexity is
        // computed, attaches to nothing, and the entity reports the default
        // forever with no test failing and no error logged.
        let src = "\
struct Foo { void bar(int a); };
void Foo::bar(int a) { if (a > 0) { return; } }
";
        let mut p = tree_sitter::Parser::new();
        p.set_language(&tree_sitter_cpp::LANGUAGE.into()).unwrap();
        let tree = p.parse(src, None).unwrap();
        let all = compute_all_cyclomatic(&tree, src, "m.cpp", Language::Cpp);
        let key = all
            .keys()
            .find(|k| k.contains("bar"))
            .unwrap_or_else(|| panic!("the out-of-line method was not measured: {all:?}"));
        assert!(
            key.ends_with("Foo::bar"),
            "the key must carry the qualifying scope or the join misses: {key}"
        );
        assert_eq!(all[key], 2);
    }

    #[test]
    fn a_plain_c_function_is_named_and_measured() {
        // `c_family_declarator_name` unwraps declarators until it reaches one
        // of four naming kinds. Break that chain and C functions get no name,
        // no key, and no complexity — the language most of the regulated
        // corpus is written in.
        let src = "int f(int a) { if (a > 0) { return 1; } return 0; }\n";
        assert_eq!(
            complexity_of(src, Language::C, tree_sitter_c::LANGUAGE.into(), "::f"),
            2
        );
    }

    #[test]
    fn a_kotlin_function_is_named_however_the_grammar_exposes_it() {
        // The Kotlin arm exists because the grammar exposes the name
        // positionally rather than as a `name` field. Delete the arm and the
        // generic fallback returns None for every Kotlin function.
        let src = "fun f(a: Int): Int { if (a > 0) { return 1 }\n return 0 }\n";
        assert_eq!(
            complexity_of(
                src,
                Language::Kotlin,
                tree_sitter_kotlin_ng::LANGUAGE.into(),
                "::f"
            ),
            2
        );
    }

    #[test]
    fn a_function_with_nothing_to_decide_scores_one() {
        // McCabe's base. Zero would shift every threshold in the product by
        // one, and the "1 +" is a single token nothing else pins.
        assert_eq!(
            go_complexity("package m\nfunc f() int { return 42 }\n", "f"),
            1
        );
    }

    #[test]
    fn arithmetic_is_not_a_decision() {
        // `binary_expression` is a decision kind for Go, JS, TS, Rust, Java and
        // C# — six languages — and the ONLY thing separating `a && b` from
        // `a + b` is the operator check inside it. Without that check every
        // arithmetic expression in the corpus becomes a decision point, and
        // complexity stops meaning branching at all.
        let src = "package m\nfunc f(a, b, c int) int { return a + b*c - a/b }\n";
        assert_eq!(
            go_complexity(src, "f"),
            1,
            "arithmetic was counted as branching"
        );

        // Comparisons are binary expressions too, and deciding nothing on
        // their own: `return a > b` has one exit.
        let cmp = "package m\nfunc f(a, b int) bool { return a > b }\n";
        assert_eq!(
            go_complexity(cmp, "f"),
            1,
            "a comparison was counted as branching"
        );
    }

    #[test]
    fn an_else_is_not_a_second_decision() {
        // The stated rule: `else` is the path taken when the decision already
        // counted goes the other way. `if/else` has two paths, so complexity 2.
        let plain = "package m\nfunc f(a int) int { if a > 0 { return 1 }\n return 0 }\n";
        let with_else =
            "package m\nfunc f(a int) int { if a > 0 { return 1 } else { return 0 } }\n";
        assert_eq!(go_complexity(plain, "f"), 2);
        assert_eq!(
            go_complexity(with_else, "f"),
            2,
            "the else branch was counted as a decision of its own"
        );

        // `else if` IS a second decision — it tests something new.
        let else_if =
            "package m\nfunc f(a int) int { if a > 0 { return 1 } else if a < 0 { return -1 }\n return 0 }\n";
        assert_eq!(go_complexity(else_if, "f"), 3);
    }

    #[test]
    fn every_loop_and_branch_form_adds_exactly_one() {
        // One decision each, counted once. A kind listed twice, or a container
        // counted alongside its branches, inflates every function using it.
        for (label, body, expected) in [
            ("if", "if a > 0 { }", 2),
            ("for", "for i := 0; i < a; i++ { }", 2),
            ("range", "for range []int{} { }", 2),
            ("two ifs", "if a > 0 { }\n if a > 1 { }", 3),
            ("nested if", "if a > 0 { if a > 1 { } }", 3),
        ] {
            let src = format!("package m\nfunc f(a int) {{ {body} }}\n");
            assert_eq!(go_complexity(&src, "f"), expected, "{label}");
        }
    }

    #[test]
    fn go_expression_switch_counts_each_case_not_the_container() {
        // 3 cases + default → 1 (base) + 3 = 4. The switch container adds
        // nothing; default is the fall-through path, like an else.
        let src = "\
package m\n\
func f(x int) int {\n\
\tswitch x {\n\
\tcase 1:\n\t\treturn 1\n\
\tcase 2:\n\t\treturn 2\n\
\tcase 3:\n\t\treturn 3\n\
\tdefault:\n\t\treturn 0\n\
\t}\n\
}\n";
        assert_eq!(go_complexity(src, "f"), 4);
    }

    #[test]
    fn go_type_switch_counts_each_type_case() {
        // 2 type cases + default → 1 + 2 = 3.
        let src = "\
package m\n\
func g(v interface{}) int {\n\
\tswitch v.(type) {\n\
\tcase int:\n\t\treturn 1\n\
\tcase string:\n\t\treturn 2\n\
\tdefault:\n\t\treturn 0\n\
\t}\n\
}\n";
        assert_eq!(go_complexity(src, "g"), 3);
    }

    #[test]
    fn go_select_counts_each_communication_case_once() {
        // 2 communication cases → 1 + 2 = 3. Previously the select CONTAINER
        // also counted (double-charging the construct).
        let src = "\
package m\n\
func h(a, b chan int) int {\n\
\tselect {\n\
\tcase x := <-a:\n\t\treturn x\n\
\tcase y := <-b:\n\t\treturn y\n\
\t}\n\
}\n";
        assert_eq!(go_complexity(src, "h"), 3);
    }

    #[test]
    fn go_nested_boolean_operators_count_per_operator() {
        // if (1) + && (1) + || (1) → 1 + 3 = 4.
        let src = "\
package m\n\
func k(a, b, c bool) int {\n\
\tif a && b || c {\n\t\treturn 1\n\t}\n\
\treturn 0\n\
}\n";
        assert_eq!(go_complexity(src, "k"), 4);
    }

    #[test]
    fn go_switch_inside_if_composes_exactly() {
        // if (1) + 2 cases (2) → 1 + 3 = 4; neither switch container nor
        // default adds anything.
        let src = "\
package m\n\
func z(x int, on bool) int {\n\
\tif on {\n\
\t\tswitch x {\n\
\t\tcase 1:\n\t\t\treturn 1\n\
\t\tcase 2:\n\t\t\treturn 2\n\
\t\tdefault:\n\t\t\treturn 9\n\
\t\t}\n\
\t}\n\
\treturn 0\n\
}\n";
        assert_eq!(go_complexity(src, "z"), 4);
    }

    #[test]
    fn compute_all_cyclomatic_bails_out_under_a_cancelled_scope() {
        // The cyclomatic pass is post-parse AST work that runs on the analyzer's
        // own thread. It must honour cancellation so a timed-out request stops
        // burning the thread (and its concurrency permit) mid-computation. Build
        // a tree with many functions spread well past the walk's 1024-node poll
        // stride: an uncancelled run records them all; a run under an already-
        // cancelled `CancelScope` bails mid-walk and records far fewer.
        let mut src = String::new();
        for i in 0..600 {
            src.push_str(&format!(
                "def f_{i}(a, b):\n    if a:\n        return b\n    return a\n\n"
            ));
        }
        let mut p = tree_sitter::Parser::new();
        p.set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        let tree = p.parse(&src, None).unwrap();

        let full = compute_all_cyclomatic(&tree, &src, "m.py", Language::Python);
        assert!(
            full.len() >= 600,
            "uncancelled run records every function, got {}",
            full.len()
        );

        let token = crate::cancel::CancellationToken::new();
        token.cancel();
        let _scope = crate::cancel::CancelScope::install(Some(&token));
        let partial = compute_all_cyclomatic(&tree, &src, "m.py", Language::Python);
        assert!(
            partial.len() < full.len(),
            "cancelled cyclomatic pass must bail early: {} of {} functions recorded",
            partial.len(),
            full.len(),
        );
    }

    #[test]
    fn nested_named_function_does_not_inflate_parent_complexity() {
        // `outer` has one `if` (→ complexity 2); the nested `inner` has two `if`
        // (→ complexity 3). The old full-subtree walk counted inner's two
        // decisions inside outer too, inflating outer to 4. Pruning at the
        // nested named def fixes outer to its OWN decisions.
        let src = "\
def outer(a):
    if a:
        def inner(b):
            if b:
                return 1
            if not b:
                return 2
        return inner
    return None
";
        let mut p = tree_sitter::Parser::new();
        p.set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        let tree = p.parse(src, None).unwrap();
        let map = compute_all_cyclomatic(&tree, src, "m.py", Language::Python);
        let outer = map
            .iter()
            .find(|(k, _)| k.ends_with("outer"))
            .map(|(_, v)| *v)
            .expect("outer recorded");
        let inner = map
            .iter()
            .find(|(k, _)| k.ends_with("inner"))
            .map(|(_, v)| *v)
            .expect("inner recorded");
        assert_eq!(
            outer, 2,
            "outer must exclude the nested function's decisions (was 4)"
        );
        assert_eq!(inner, 3, "inner counts its own two `if`s");
    }

    #[test]
    fn python_with_statements_are_not_decisions() {
        // 2 nested `with` + 1 `if` → EXACTLY 1 (base) + 1 (if) = 2.
        // `with` acquires a resource; there is no alternate path. The old
        // list counted each `with_statement`, reporting 4 here.
        let src = "\
def f(a):
    with open(a) as f1:
        with open(a) as f2:
            if a:
                return 1
    return 0
";
        let mut p = tree_sitter::Parser::new();
        p.set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        let tree = p.parse(src, None).unwrap();
        let map = compute_all_cyclomatic(&tree, src, "m.py", Language::Python);
        let (key, cx) = map.iter().next().expect("f measured");
        assert!(key.ends_with("::f"), "key joins the entity: {key}");
        assert_eq!(*cx, 2, "1 base + 1 if; `with` must add nothing");
    }

    #[test]
    fn ada_case_counts_alternatives_once_and_excludes_others() {
        // case with alternatives `1`, `2 | 3`, `others` → EXACTLY
        // 1 (base) + 2 (non-others alternatives) = 3.
        // The old list counted the `case_statement` CONTAINER too and the
        // `others` fall-through, reporting 5.
        let src = "\
function F (X : Integer) return Integer is
begin
   case X is
      when 1 =>
         return 1;
      when 2 | 3 =>
         return 2;
      when others =>
         return 0;
   end case;
end F;
";
        let mut p = tree_sitter::Parser::new();
        p.set_language(&tree_sitter_ada::LANGUAGE.into()).unwrap();
        let tree = p.parse(src, None).unwrap();
        let map = compute_all_cyclomatic(&tree, src, "m.adb", Language::Ada);
        let (key, cx) = map
            .iter()
            .find(|(k, _)| k.ends_with("F"))
            .expect("Ada function F must be measured (key joins the entity)");
        assert!(key.starts_with("m.adb"), "qualified key: {key}");
        assert_eq!(
            *cx, 3,
            "1 base + 2 decision alternatives; container and `others` add nothing"
        );
    }

    #[test]
    fn ada_cyclomatic_keys_join_the_extracted_entities() {
        // A PACKAGED subprogram: the metric key must byte-equal the entity's
        // `qualified_name` (built from the innermost package), or the
        // metrics-by-entity join silently misses for all real Ada code.
        let src = "\
package body Pkg is
   function F (X : Integer) return Integer is
   begin
      if X > 0 then
         return 1;
      end if;
      return 0;
   end F;
end Pkg;
";
        let mut p = tree_sitter::Parser::new();
        p.set_language(&tree_sitter_ada::LANGUAGE.into()).unwrap();
        let tree = p.parse(src, None).unwrap();
        let map = compute_all_cyclomatic(&tree, src, "pkg.adb", Language::Ada);

        let mut entities = Vec::new();
        crate::parser::ada::extract_entities(&tree, src, "pkg.adb", &mut entities);
        let f = entities
            .iter()
            .find(|e| e.name == "F")
            .expect("entity F extracted");
        assert_eq!(
            map.get(&f.qualified_name).copied(),
            Some(2),
            "metric key must equal the entity qualified_name `{}` — map keys: {:?}",
            f.qualified_name,
            map.keys().collect::<Vec<_>>(),
        );
    }

    /// The same fall-through rule the Go comment claims for every language —
    /// verified false before this fix for Java/C/C++/C#/Kotlin, whose
    /// grammars reuse the branch kind for `default:` / `else ->`.
    #[test]
    fn default_branches_are_not_decisions_in_java_c_csharp_kotlin() {
        // Each fixture: 2 real cases + 1 default/else → EXACTLY 1 + 2 = 3.
        let java = "class A { int f(int x){ switch(x){ case 1: return 1; case 2: return 2; default: return 0; } } }";
        let mut p = tree_sitter::Parser::new();
        p.set_language(&tree_sitter_java::LANGUAGE.into()).unwrap();
        let t = p.parse(java, None).unwrap();
        let m = compute_all_cyclomatic(&t, java, "A.java", Language::Java);
        assert_eq!(
            m.values().copied().collect::<Vec<_>>(),
            vec![3],
            "java: {m:?}"
        );

        let c =
            "int f(int x){ switch(x){ case 1: return 1; case 2: return 2; default: return 0; } }";
        let mut pc = tree_sitter::Parser::new();
        pc.set_language(&tree_sitter_c::LANGUAGE.into()).unwrap();
        let tc = pc.parse(c, None).unwrap();
        let mc = compute_all_cyclomatic(&tc, c, "a.c", Language::C);
        assert_eq!(
            mc.values().copied().collect::<Vec<_>>(),
            vec![3],
            "c: {mc:?}"
        );

        let cs = "class A { int F(int x){ switch(x){ case 1: return 1; case 2: return 2; default: return 0; } } }";
        let mut ps = tree_sitter::Parser::new();
        ps.set_language(&tree_sitter_c_sharp::LANGUAGE.into())
            .unwrap();
        let ts = ps.parse(cs, None).unwrap();
        let ms = compute_all_cyclomatic(&ts, cs, "A.cs", Language::CSharp);
        assert_eq!(
            ms.values().copied().collect::<Vec<_>>(),
            vec![3],
            "csharp: {ms:?}"
        );

        let kt = "fun f(x: Int): Int = when (x) { 1 -> 1\n 2 -> 2\n else -> 0 }";
        let mut pk = tree_sitter::Parser::new();
        pk.set_language(&tree_sitter_kotlin_ng::LANGUAGE.into())
            .unwrap();
        let tk = pk.parse(kt, None).unwrap();
        let mk = compute_all_cyclomatic(&tk, kt, "M.kt", Language::Kotlin);
        assert_eq!(
            mk.values().copied().collect::<Vec<_>>(),
            vec![3],
            "kotlin: {mk:?}"
        );
    }

    #[test]
    fn test_decision_node_kinds_non_empty() {
        assert!(!decision_node_kinds(Language::Python).is_empty());
        assert!(!decision_node_kinds(Language::JavaScript).is_empty());
        assert!(!decision_node_kinds(Language::TypeScript).is_empty());
        assert!(!decision_node_kinds(Language::Tsx).is_empty());
        assert!(!decision_node_kinds(Language::Rust).is_empty());
    }

    /// PARITY: C `function_definition` (name in `declarator` field) and Kotlin
    /// `function_declaration` (positional name) must land in the cyclomatic map
    /// like every other language — previously dropped by the bare `name`-field
    /// lookup.
    #[test]
    fn c_and_kotlin_functions_recorded_in_cyclomatic_map() {
        // C: name nests in the `declarator` field; one `if` → complexity 2.
        let c_src = "int add(int a, int b){ if(a>b) return a; return b; }";
        let mut pc = tree_sitter::Parser::new();
        pc.set_language(&tree_sitter_c::LANGUAGE.into()).unwrap();
        let c_tree = pc.parse(c_src, None).unwrap();
        let c_map = compute_all_cyclomatic(&c_tree, c_src, "a.c", Language::C);
        let (_, c_cx) = c_map
            .iter()
            .find(|(k, _)| k.ends_with("add"))
            .expect("C function `add` must be recorded in the cyclomatic map");
        assert!(
            *c_cx >= 2,
            "add cyclomatic {} should be >= 2 (one `if`)",
            c_cx
        );

        // Kotlin: `function_declaration` name; one `if` expression → complexity 2.
        let kt_src = "fun foo(x: Int): Int { return if (x > 0) 1 else 2 }";
        let mut pk = tree_sitter::Parser::new();
        pk.set_language(&tree_sitter_kotlin_ng::LANGUAGE.into())
            .unwrap();
        let kt_tree = pk.parse(kt_src, None).unwrap();
        let kt_map = compute_all_cyclomatic(&kt_tree, kt_src, "M.kt", Language::Kotlin);
        let (_, kt_cx) = kt_map
            .iter()
            .find(|(k, _)| k.ends_with("foo"))
            .expect("Kotlin function `foo` must be recorded in the cyclomatic map");
        assert!(
            *kt_cx >= 2,
            "foo cyclomatic {} should be >= 2 (one `if`)",
            kt_cx
        );
    }
}
