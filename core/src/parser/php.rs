//! PHP: declarations, imports, inheritance and calls.
//!
//! A file's entities are named after the file and their enclosing class, as
//! every other language's are (`src/Billing.php::Billing::charge`); the
//! namespace a file declares is its package, the key cross-file visibility
//! reads, not a segment of the name.
//!
//! Calls are written the way the resolver reads them for Java and C#: a
//! receiver, a dot, the member. `$this->send()` is `this.send`, `$b->send()`
//! is `b.send`, `Str::upper()` is `Str.upper`, `parent::boot()` is
//! `super.boot`, `new Billing()` is `new Billing`. A name a `use` imports
//! under an alias is written whole, `A::first()` under `use App\Arr as A;`
//! being `App.Arr.first`. A qualified name is
//! written whole, as PHP resolves it: `new Node\Expr()` is `new
//! App.Node.Expr` under `use App\Node;`, and `new Shop.Node.Expr` in the
//! namespace `Shop` with no such `use`.

use std::collections::HashMap;

use super::{node_text, qualified_name};

pub(crate) mod arrays;
use crate::models::{
    CallEdge, Dependency, DependencyStrength, DependencyType, Entity, EntityKind, Visibility,
};

/// The node kinds that are named callables.
const FUNCTION_NODE_KINDS: &[&str] = &["function_definition", "method_declaration"];

/// Scope-qualifying ancestors: the type declarations, and the callables, so a
/// function declared inside another keeps a name of its own.
pub(crate) const SCOPE_KINDS: &[&str] = &[
    "class_declaration",
    "interface_declaration",
    "trait_declaration",
    "enum_declaration",
    "function_definition",
    "method_declaration",
];

/// The constructs PHP writes like calls and runs itself: no function is
/// called, and none could be declared under these names.
const LANGUAGE_CONSTRUCTS: &[&str] = &["isset", "empty", "unset", "eval", "exit", "die"];

/// The declaration node kinds that become entities, and the kind each becomes.
const PHP_ENTITY_KINDS: &[(&str, EntityKind)] = &[
    ("class_declaration", EntityKind::Class),
    ("interface_declaration", EntityKind::Interface),
    ("trait_declaration", EntityKind::Trait),
    ("enum_declaration", EntityKind::Enum),
    ("method_declaration", EntityKind::Method),
    ("function_definition", EntityKind::Function),
];

/// Read one file's entities, imports, inheritance and, when asked, calls, in
/// one walk.
pub fn extract_core_facts(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
    dependencies: &mut Vec<Dependency>,
    call_edges: Option<&mut Vec<CallEdge>>,
) {
    let names = FileNames::of(tree, source);
    let mut scopes = crate::parser::ScopeTracker::new(
        source,
        file_path,
        FUNCTION_NODE_KINDS,
        "name",
        SCOPE_KINDS,
    );
    let mut calls = call_edges;
    let mut open = OpenCallables::default();
    crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
        if let Some(closure) = open.enter(node, source, file_path, scopes) {
            entities.push(closure_entity(node, source, file_path, closure));
        }
        entity_node(node, source, file_path, entities, scopes);
        import_node(node, source, file_path, dependencies);
        inheritance_node(node, source, file_path, dependencies, scopes, &names);
        if let Some(calls) = calls.as_deref_mut() {
            call_node(node, source, file_path, calls, scopes, &names, &open);
        }
    });
}

/// The node kinds a PHP closure is written as: `function () use ($x) {…}`,
/// `static function ($self) {…}`, and the arrow `fn ($x) => …`.
const CLOSURE_KINDS: &[&str] = &["anonymous_function", "arrow_function"];

/// One callable the walk is inside.
#[derive(Debug, Clone)]
pub(crate) struct OpenCallable {
    /// Where its node ends.
    end_byte: usize,
    /// Its qualified name: the entity's for a named function or method,
    /// `parent::<closure#N>` for a closure.
    qualified: String,
    /// A method, or a function; a closure is a method where its parent is.
    kind: EntityKind,
    /// Whether it is a closure.
    closure: bool,
}

/// The callables open at a point of a pre-order walk, outermost first.
///
/// PHP-Parser's `Php8::initReduceCallbacks` writes 482 closures, and every
/// call in them was `initReduceCallbacks`' own: its fan-out was 212, and no
/// walk could reach a closure, which was no entity. Each closure is named
/// here by [`crate::synthetic::ClosureNames`] after the callable around it —
/// `Php8.php::Php8::initReduceCallbacks::<closure#1>` — and the extractor
/// and the facts that name a closure walk the same tree in the same order,
/// so they give it the same name.
#[derive(Debug, Default)]
pub(crate) struct OpenCallables {
    names: crate::synthetic::ClosureNames,
    open: Vec<OpenCallable>,
}

impl OpenCallables {
    /// Move to `node`, closing what ended before it and opening it when it
    /// is a callable. The closure it opens, when it is one.
    pub(crate) fn enter(
        &mut self,
        node: tree_sitter::Node,
        source: &str,
        file_path: &str,
        scopes: &crate::parser::ScopeTracker<'_>,
    ) -> Option<&OpenCallable> {
        while self
            .open
            .last()
            .is_some_and(|top| top.end_byte <= node.start_byte())
        {
            self.open.pop();
        }
        let opened = self.opened_by(node, source, file_path, scopes)?;
        self.open.push(opened);
        self.open.last().filter(|top| top.closure)
    }

    /// The callable `node` opens, if it is one.
    fn opened_by(
        &mut self,
        node: tree_sitter::Node,
        source: &str,
        file_path: &str,
        scopes: &crate::parser::ScopeTracker<'_>,
    ) -> Option<OpenCallable> {
        if CLOSURE_KINDS.contains(&node.kind()) {
            let parent = self.open.last();
            // A closure in a method is one of its class's: decision 2 of
            // the closures plan, as Python's lambda and Java's anonymous
            // `run` already are.
            let kind = match parent.map(|p| &p.kind) {
                Some(EntityKind::Method) => EntityKind::Method,
                _ => EntityKind::Function,
            };
            let qualified = self
                .names
                .next(file_path, parent.map(|p| p.qualified.as_str()));
            return Some(OpenCallable {
                end_byte: node.end_byte(),
                qualified,
                kind,
                closure: true,
            });
        }
        let kind = match node.kind() {
            "method_declaration" => EntityKind::Method,
            "function_definition" => EntityKind::Function,
            _ => return None,
        };
        let name = node_text(node.child_by_field_name("name")?, source);
        Some(OpenCallable {
            end_byte: node.end_byte(),
            qualified: qualified_name(file_path, scopes.enclosing_scope(node).as_deref(), name),
            kind,
            closure: false,
        })
    }

    /// The closure a node visited now is written in, where the innermost
    /// callable around it is one. Asked of a node that opens no callable.
    fn innermost_closure(&self) -> Option<&str> {
        self.open
            .last()
            .filter(|top| top.closure)
            .map(|top| top.qualified.as_str())
    }
}

/// The caller of a call visited now: the closure it is written in, else
/// the named function around it, else the file's own code.
fn the_caller(
    node: tree_sitter::Node,
    file_path: &str,
    scopes: &crate::parser::ScopeTracker<'_>,
    open: &OpenCallables,
) -> String {
    match open.innermost_closure() {
        Some(closure) => closure.to_string(),
        None => scopes
            .enclosing_function_qualified(node)
            .unwrap_or_else(|| format!("{file_path}::<module>")),
    }
}

/// The entity a closure is: `<closure#N>` under the callable around it, of
/// that callable's kind, with the parameters it declares.
fn closure_entity(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    closure: &OpenCallable,
) -> Entity {
    let name = closure
        .qualified
        .rsplit("::")
        .next()
        .unwrap_or(&closure.qualified)
        .to_string();
    Entity {
        qualified_name: closure.qualified.clone(),
        name,
        entity_type: closure.kind.clone(),
        file_path: file_path.to_string(),
        line_number: node.start_position().row as u32 + 1,
        end_line: Some(super::node_end_line(node)),
        source_snippet: super::node_snippet(node, source),
        content_digest: super::node_digest(node, source),
        visibility: Visibility::Public,
        documented: None,
        non_production: None,
        metadata: Default::default(),
        body_features: None,
        entry_point: None,
        parameters: parameters(node, source),
        returns_args: Vec::new(),
    }
}

/// The entity a declaration node makes, if it makes one.
fn entity_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    entities: &mut Vec<Entity>,
    scopes: &crate::parser::ScopeTracker<'_>,
) {
    let Some(entity_type) = PHP_ENTITY_KINDS
        .iter()
        .find(|(kind, _)| *kind == node.kind())
        .map(|(_, entity_type)| entity_type.clone())
    else {
        return;
    };
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let name = node_text(name_node, source).to_string();
    let scope = scopes.enclosing_scope(node);
    let is_callable = matches!(entity_type, EntityKind::Method | EntityKind::Function);
    entities.push(Entity {
        qualified_name: qualified_name(file_path, scope.as_deref(), &name),
        name,
        entity_type,
        file_path: file_path.to_string(),
        line_number: node.start_position().row as u32 + 1,
        end_line: Some(super::node_end_line(node)),
        source_snippet: super::node_snippet(node, source),
        content_digest: super::node_digest(node, source),
        visibility: visibility(node, source),
        documented: None,
        non_production: None,
        metadata: Default::default(),
        body_features: None,
        entry_point: None,
        parameters: if is_callable {
            parameters(node, source)
        } else {
            Vec::new()
        },
        returns_args: Vec::new(),
    });
}

/// `private` and `protected` as written; anything else is public, PHP's
/// default for a member and the only visibility of a type or a function.
fn visibility(node: tree_sitter::Node, source: &str) -> Visibility {
    let mut cursor = node.walk();
    let modifier = node
        .children(&mut cursor)
        .find(|c| c.kind() == "visibility_modifier")
        .map(|c| node_text(c, source));
    match modifier {
        Some("private") => Visibility::Private,
        Some("protected") => Visibility::Protected,
        _ => Visibility::Public,
    }
}

/// The names of a callable's parameters, without their `$`, in source order.
fn parameters(node: tree_sitter::Node, source: &str) -> Vec<String> {
    let Some(list) = node.child_by_field_name("parameters") else {
        return Vec::new();
    };
    let mut cursor = list.walk();
    list.named_children(&mut cursor)
        .filter_map(|p| p.child_by_field_name("name"))
        .map(|n| node_text(n, source).trim_start_matches('$').to_string())
        .collect()
}

/// A `use` of a class, an interface, a trait or an enum, as an import of the
/// name it imports, its `\` written `.`: `use App\Models\User;` imports
/// `App.Models.User`. `use function` and `use const` import no file's
/// declaration by name and are left out.
fn import_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    dependencies: &mut Vec<Dependency>,
) {
    if node.kind() != "namespace_use_declaration" || imports_no_type(node, source) {
        return;
    }
    for (_, imported) in use_clauses(node, source) {
        dependencies.push(
            Dependency::declared(
                file_path,
                imported.replace('\\', "."),
                DependencyType::Imports,
                DependencyStrength::Strong,
            )
            .at_line(super::node_start_line(node)),
        );
    }
}

/// Does this `use` declaration, or this one clause of it, start with
/// `function` or `const`? The grammar writes the word on the declaration for
/// a group — `use function A\{b, c};` — and on the clause otherwise.
fn imports_no_type(node: tree_sitter::Node, source: &str) -> bool {
    let mut cursor = node.walk();
    let kinds = node
        .children(&mut cursor)
        .take_while(|c| !c.is_named() || c.kind() == "namespace_use_clause")
        .any(|c| {
            matches!(node_text(c, source), "function" | "const")
                || (c.kind() == "namespace_use_clause" && imports_no_type(c, source))
        });
    kinds
}

/// Every name a `use` declaration imports, with the name it is known by in
/// the file: `(alias or last segment, full name without a leading \)`. A
/// group `use App\Support\{Str, Arr as A};` gives `(Str, App\Support\Str)`
/// and `(A, App\Support\Arr)`.
fn use_clauses(node: tree_sitter::Node, source: &str) -> Vec<(String, String)> {
    let mut cursor = node.walk();
    let prefix = node
        .children(&mut cursor)
        .find(|c| c.kind() == "namespace_name")
        .map(|c| node_text(c, source).to_string());
    let mut clauses = Vec::new();
    // In source order: the stack takes the children reversed.
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        if n.kind() == "namespace_use_clause" {
            if !imports_no_type(n, source) {
                clauses.extend(use_clause(n, source, prefix.as_deref()));
            }
            continue;
        }
        let mut inner = n.walk();
        let children: Vec<_> = n.named_children(&mut inner).collect();
        stack.extend(children.into_iter().rev());
    }
    clauses
}

/// The functions a `use function` declaration imports, by the name each is
/// called with: `use function Ramsey\Uuid\v1;` in ramsey-uuid's
/// `FunctionsTest` makes `v1()` the `v1` of `Ramsey\Uuid`, which PHP calls
/// whatever the namespace the call is written in declares. A `use const`
/// imports none.
fn imported_functions(node: tree_sitter::Node, source: &str) -> Vec<(String, String)> {
    let says_function = |n: tree_sitter::Node| {
        let mut cursor = n.walk();
        let found = n
            .children(&mut cursor)
            .any(|c| !c.is_named() && node_text(c, source) == "function");
        found
    };
    let mut cursor = node.walk();
    let prefix = node
        .children(&mut cursor)
        .find(|c| c.kind() == "namespace_name")
        .map(|c| node_text(c, source).to_string());
    let whole = says_function(node);
    let mut found = Vec::new();
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        if n.kind() == "namespace_use_clause" {
            if whole || says_function(n) {
                found.extend(use_clause(n, source, prefix.as_deref()));
            }
            continue;
        }
        let mut inner = n.walk();
        stack.extend(n.named_children(&mut inner));
    }
    found
}

/// One clause of a `use`: what it is called in the file, and what it names.
fn use_clause(
    clause: tree_sitter::Node,
    source: &str,
    prefix: Option<&str>,
) -> Option<(String, String)> {
    let mut cursor = clause.walk();
    let names: Vec<tree_sitter::Node> = clause.named_children(&mut cursor).collect();
    let written = node_text(*names.first()?, source).trim_start_matches('\\');
    let full = match prefix {
        Some(prefix) => format!("{prefix}\\{written}"),
        None => written.to_string(),
    };
    let known_as = names.get(1).map_or_else(
        || last_segment(&full).to_string(),
        |alias| node_text(*alias, source).to_string(),
    );
    Some((known_as, full))
}

/// The last segment of a `\`-separated name.
fn last_segment(name: &str) -> &str {
    name.rsplit('\\').next().unwrap_or(name)
}

/// What a file's names mean: the `use` declarations and the namespaces it
/// declares.
struct FileNames {
    /// Every alias a `use` gives a type, to the type's own name: `use
    /// App\Support\Arr as A;` maps `A` to `Arr`.
    aliases: HashMap<String, String>,
    /// Every name a `use` binds, to the whole name it imports: `use App\Node;`
    /// maps `Node` to `App\Node`.
    imports: HashMap<String, String>,
    /// Where each `namespace` declaration starts, and the name it declares, in
    /// source order.
    namespaces: Vec<(usize, String)>,
    /// Every function a `use function` imports, by the name it is called
    /// with: `use function Ramsey\Uuid\v1;` maps `v1` to `Ramsey\Uuid\v1`.
    functions: HashMap<String, String>,
}

impl FileNames {
    /// Read them off the file's top level.
    fn of(tree: &tree_sitter::Tree, source: &str) -> Self {
        let mut names = FileNames {
            aliases: HashMap::new(),
            imports: HashMap::new(),
            namespaces: Vec::new(),
            functions: HashMap::new(),
        };
        let mut cursor = tree.root_node().walk();
        for node in tree.root_node().named_children(&mut cursor) {
            match node.kind() {
                "namespace_use_declaration" if imports_no_type(node, source) => {
                    names.functions.extend(imported_functions(node, source));
                }
                "namespace_use_declaration" => {
                    for (known_as, full) in use_clauses(node, source) {
                        let own = last_segment(&full);
                        if known_as != own {
                            names.aliases.insert(known_as.clone(), own.to_string());
                        }
                        names.imports.insert(known_as, full);
                    }
                }
                "namespace_definition" => {
                    let mut inner = node.walk();
                    let declared = node
                        .named_children(&mut inner)
                        .find(|c| c.kind() == "namespace_name")
                        .map(|c| node_text(c, source).to_string());
                    names
                        .namespaces
                        .push((node.start_byte(), declared.unwrap_or_default()));
                }
                _ => {}
            }
        }
        names
    }

    /// The whole name a QUALIFIED class or function name stands for at byte
    /// `at`, as PHP resolves it: `\A\B` is `A\B`; a name whose first segment
    /// no `use` binds is under the namespace in force there; one whose first
    /// segment a `use` binds continues that import. `None` for an
    /// unqualified name, `\A` included.
    fn qualified(&self, written: &str, at: usize) -> Option<String> {
        if let Some(whole) = written.strip_prefix('\\') {
            return whole.contains('\\').then(|| whole.to_string());
        }
        let (first, rest) = written.split_once('\\')?;
        match self.imports.get(first) {
            Some(imported) => Some(format!("{imported}\\{rest}")),
            None => Some(self.under_the_namespace(written, at)),
        }
    }

    /// `name` inside the namespace in force at byte `at`.
    fn under_the_namespace(&self, name: &str, at: usize) -> String {
        let namespace = self
            .namespaces
            .iter()
            .take_while(|(start, _)| *start <= at)
            .last()
            .map_or("", |(_, declared)| declared.as_str());
        if namespace.is_empty() {
            name.to_string()
        } else {
            format!("{namespace}\\{name}")
        }
    }

    /// A function name as the resolver reads it: a qualified one whole, its
    /// `\` written `.`; an unqualified one as written, which PHP looks for in
    /// the namespace and then in the global one.
    fn spelled(&self, name: tree_sitter::Node, source: &str) -> String {
        let written = node_text(name, source);
        // AN ALIAS IS SPELLED WHOLE: `NonstandardUuidBuilder` and the
        // `UuidBuilder` beside it are two classes of one short name.
        let aliased = self.aliases.contains_key(written);
        if let (true, Some(imported)) = (aliased, self.imports.get(written)) {
            return imported.replace('\\', ".");
        }
        match self.qualified(written, name.start_byte()) {
            Some(whole) => whole.replace('\\', "."),
            None => type_name(written, &self.aliases),
        }
    }

    /// A class name whole, its `\` written `.`: an unqualified name under
    /// the import that binds it, else under the namespace; a qualified one as
    /// [`Self::qualified`] reads it. `\Countable` is `Countable`.
    fn whole(&self, name: tree_sitter::Node, source: &str) -> String {
        self.whole_of(node_text(name, source), name.start_byte())
    }

    /// [`Self::whole`] of a name as written at byte `at`.
    fn whole_of(&self, written: &str, at: usize) -> String {
        let whole = match self.imports.get(written) {
            Some(imported) => imported.clone(),
            None if written.starts_with('\\') => written.trim_start_matches('\\').to_string(),
            None => self
                .qualified(written, at)
                .unwrap_or_else(|| self.under_the_namespace(written, at)),
        };
        whole.replace('\\', ".")
    }

    /// A class name as the resolver reads it. An unqualified name no `use`
    /// binds is a class of the namespace in force, as PHP reads it — a class
    /// name never falls back to the global namespace — so `Helpers` in the
    /// namespace `Acme` is `Acme.Helpers`. Every other name as [`Self::spelled`].
    fn class_spelled(&self, name: tree_sitter::Node, source: &str) -> String {
        let written = node_text(name, source);
        if written.contains('\\') || self.imports.contains_key(written) {
            return self.spelled(name, source);
        }
        self.under_the_namespace(written, name.start_byte())
            .replace('\\', ".")
    }
}

/// `extends` and `implements` of a class or an enum, `extends` of an
/// interface, and the traits a class `use`s — a trait's methods are the
/// class's own, which is what `extends` already says to the resolver.
fn inheritance_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    dependencies: &mut Vec<Dependency>,
    scopes: &crate::parser::ScopeTracker<'_>,
    names: &FileNames,
) {
    if !matches!(
        node.kind(),
        "class_declaration" | "interface_declaration" | "enum_declaration" | "trait_declaration"
    ) {
        return;
    }
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let scope = scopes.enclosing_scope(node);
    let source_qn = qualified_name(file_path, scope.as_deref(), node_text(name_node, source));
    for (base, dep_type) in supertypes(node, source, names) {
        dependencies.push(Dependency::declared(
            source_qn.clone(),
            base,
            dep_type,
            DependencyStrength::Strong,
        ));
    }
}

/// What a type declaration extends, implements or uses, each by its whole
/// name: `extends Uuid` under `use Ramsey\Uuid\Uuid;` is `Ramsey.Uuid.Uuid`,
/// which tells it from the other `Uuid` a tree may declare.
fn supertypes(
    node: tree_sitter::Node,
    source: &str,
    names: &FileNames,
) -> Vec<(String, DependencyType)> {
    let mut found = Vec::new();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        let dep_type = match child.kind() {
            "base_clause" => DependencyType::Extends,
            "class_interface_clause" => DependencyType::Implements,
            "declaration_list" => {
                found.extend(used_traits(child, source, names));
                continue;
            }
            _ => continue,
        };
        let mut inner = child.walk();
        for named in child.named_children(&mut inner) {
            found.push((names.whole(named, source), dep_type.clone()));
        }
    }
    found
}

/// The traits a class body `use`s, by their whole names.
fn used_traits(
    body: tree_sitter::Node,
    source: &str,
    names: &FileNames,
) -> Vec<(String, DependencyType)> {
    let mut found = Vec::new();
    let mut cursor = body.walk();
    for member in body.named_children(&mut cursor) {
        if member.kind() != "use_declaration" {
            continue;
        }
        let mut inner = member.walk();
        for named in member.named_children(&mut inner) {
            if matches!(named.kind(), "name" | "qualified_name") {
                found.push((names.whole(named, source), DependencyType::Extends));
            }
        }
    }
    found
}

/// The call a node writes, if it writes one.
fn call_node(
    node: tree_sitter::Node,
    source: &str,
    file_path: &str,
    calls: &mut Vec<CallEdge>,
    scopes: &crate::parser::ScopeTracker<'_>,
    names: &FileNames,
    open: &OpenCallables,
) {
    if a_first_class_callable(node) {
        return;
    }
    let Some(callee) = callee_of(node, source, names) else {
        return;
    };
    calls.push(CallEdge {
        caller: the_caller(node, file_path, scopes, open),
        callee,
        file_path: file_path.to_string(),
        line_number: super::call_site_line(node),
        resolution: None,
        resolved_by: None,
        placed_by: None,
        wrote: None,
        column: Some(super::call_site_column(node)),
        declaration_line: None,
        open_reason: None,
    });
}

/// `$this->handleError(...)`: PHP 8.1's first-class callable syntax. The
/// three dots are the whole argument list, and the expression builds a
/// `Closure` of the method — a reference, which calls nothing where it is
/// written: monolog hands it to `set_error_handler`.
fn a_first_class_callable(node: tree_sitter::Node) -> bool {
    node.child_by_field_name("arguments")
        .is_some_and(|arguments| {
            let mut cursor = arguments.walk();
            let found = arguments
                .named_children(&mut cursor)
                .any(|a| a.kind() == "variadic_placeholder");
            found
        })
}

/// The callee a call node writes, in the resolver's spelling.
fn callee_of(node: tree_sitter::Node, source: &str, names: &FileNames) -> Option<String> {
    match node.kind() {
        "function_call_expression" => {
            let function = node.child_by_field_name("function")?;
            let written = node_text(function, source);
            if let Some(imported) = names.functions.get(written) {
                return Some(imported.replace('\\', "."));
            }
            (matches!(function.kind(), "name" | "qualified_name")
                && !LANGUAGE_CONSTRUCTS.contains(&written.to_ascii_lowercase().as_str()))
            .then(|| names.spelled(function, source))
        }
        "member_call_expression" | "nullsafe_member_call_expression" => {
            let object = receiver(node.child_by_field_name("object")?, source, names)?;
            let name = node.child_by_field_name("name")?;
            Some(format!("{object}.{}", node_text(name, source)))
        }
        "scoped_call_expression" => {
            let scope = scope_receiver(node.child_by_field_name("scope")?, source, names)?;
            let name = node.child_by_field_name("name")?;
            Some(format!("{scope}.{}", node_text(name, source)))
        }
        "object_creation_expression" => {
            let mut cursor = node.walk();
            let created = node
                .named_children(&mut cursor)
                .find(|c| matches!(c.kind(), "name" | "qualified_name"))?;
            // `new self` and `new static` construct the class they are
            // written in, which is what the source names.
            let class = match node_text(created, source) {
                "self" | "static" => owning_type(node, source)?,
                _ => names.class_spelled(created, source),
            };
            Some(format!("new {class}"))
        }
        _ => None,
    }
}

/// A name written in code, as the resolver reads it: its last segment, under
/// the name an alias stands for.
fn type_name(written: &str, aliases: &HashMap<String, String>) -> String {
    let last = last_segment(written.trim_start_matches('\\'));
    aliases
        .get(last)
        .cloned()
        .unwrap_or_else(|| last.to_string())
}

/// The receiver of `->`: `$this` is `this`, `$x` is `x`, `$this->user` is
/// `this.user`, and a call is that call, as the resolver reads a chain:
/// `Uuid::fromString($s)->getHex()` is `Uuid.fromString().getHex`. Anything
/// else — an array element, a variable variable — writes no name the
/// resolver can follow, and the call is written with no receiver it could
/// misread: `None`.
fn receiver(object: tree_sitter::Node, source: &str, names: &FileNames) -> Option<String> {
    match object.kind() {
        "member_call_expression"
        | "nullsafe_member_call_expression"
        | "scoped_call_expression"
        | "function_call_expression"
        | "object_creation_expression" => Some(format!("{}()", callee_of(object, source, names)?)),
        "parenthesized_expression" => receiver(object.named_child(0)?, source, names),
        // `(clone $builder)->as('bar')` in PHP-Parser's
        // `TraitUseAdaptationTest`: a clone is an object of the class it was
        // cloned from, so the call is on what `$builder` is.
        "clone_expression" => receiver(object.named_child(0)?, source, names),
        // `($this->unwrapped ?? $this->unwrap())->getHex()`: either side is
        // the value, and both are declared the same class — the left one
        // is written for it.
        "binary_expression" => {
            what_a_coalesce_holds(object, source)?;
            receiver(object.child_by_field_name("left")?, source, names)
        }
        "variable_name" => Some(
            node_text(object, source)
                .trim_start_matches('$')
                .to_string(),
        ),
        "member_access_expression" | "nullsafe_member_access_expression" => {
            if let Some(built) = the_object_just_built_into(object, source) {
                return receiver(built, source, names);
            }
            let inner = receiver(object.child_by_field_name("object")?, source, names)?;
            let name = object.child_by_field_name("name")?;
            Some(format!("{inner}.{}", node_text(name, source)))
        }
        _ => None,
    }
}

/// `$self->semValue->setAttribute('kind', …)` the statement after
/// `$self->semValue = new Stmt\Namespace_(…);`, as PHP-Parser's generated
/// parsers write it: the property holds the object the statement before
/// built, and the call is on that — the construction it reads. Only the
/// statement right after, in the same block, where it writes the property
/// nowhere itself; a class built as `self`, `static` or an anonymous class
/// says nothing.
///
/// THE READ ITSELF IS THAT STATEMENT'S: a closure written there runs when it
/// is called, after whatever came later — `$cb = function () { return
/// $this->semValue->m(); };` and then `$this->semValue = new B();` — and an
/// `if` may run it never. A call written before the read in the statement
/// runs first, and may build something else there.
fn the_object_just_built_into<'t>(
    property: tree_sitter::Node<'t>,
    source: &str,
) -> Option<tree_sitter::Node<'t>> {
    let written = node_text(property, source);
    let statement = the_statement_holding(property)?;
    if a_call_runs_before(statement, property) {
        return None;
    }
    let before = statement.prev_named_sibling()?;
    let assignment = before.named_child(0)?;
    let right = assignment.child_by_field_name("right")?;
    let assigned_here = {
        let mut found = false;
        super::walk_tree(statement, &mut |n| {
            found |= n.kind().ends_with("assignment_expression")
                && n.child_by_field_name("left")
                    .is_some_and(|left| node_text(left, source) == written);
        });
        found
    };
    let built = before.kind() == "expression_statement"
        && assignment.kind() == "assignment_expression"
        && assignment
            .child_by_field_name("left")
            .is_some_and(|left| node_text(left, source) == written)
        && right.kind() == "object_creation_expression";
    if !built || assigned_here {
        return None;
    }
    let mut cursor = right.walk();
    let created = right
        .named_children(&mut cursor)
        .find(|c| matches!(c.kind(), "name" | "qualified_name"))?;
    (!matches!(node_text(created, source), "self" | "static")).then_some(right)
}

/// The statement a read is written directly in: an expression or a
/// `return`, with no callable, condition or loop between them.
fn the_statement_holding(read: tree_sitter::Node) -> Option<tree_sitter::Node> {
    use crate::parser::parents::Up;
    let mut at = read.up()?;
    loop {
        match at.kind() {
            "expression_statement" | "return_statement" => return Some(at),
            kind if kind.ends_with("_statement")
                || kind.ends_with("_clause")
                || CALLABLE_KINDS.contains(&kind) =>
            {
                return None;
            }
            _ => at = at.up()?,
        }
    }
}

/// Is a call written in `statement` before `read`, outside it? PHP runs it
/// first.
fn a_call_runs_before(statement: tree_sitter::Node, read: tree_sitter::Node) -> bool {
    let mut found = false;
    super::walk_tree(statement, &mut |n| {
        found |= matches!(
            n.kind(),
            "member_call_expression"
                | "nullsafe_member_call_expression"
                | "scoped_call_expression"
                | "function_call_expression"
                | "object_creation_expression"
        ) && n.end_byte() <= read.start_byte();
    });
    found
}

/// The scope of `::`: `self` and `static` are `this`, `parent` is `super`,
/// a class name is that class's name.
fn scope_receiver(scope: tree_sitter::Node, source: &str, names: &FileNames) -> Option<String> {
    match node_text(scope, source) {
        "self" | "static" => Some("this".to_string()),
        "parent" => Some("super".to_string()),
        _ if matches!(scope.kind(), "name" | "qualified_name") => {
            Some(names.class_spelled(scope, source))
        }
        _ => None,
    }
}

/// Every class a file's `use` declarations import, bound under its own name —
/// the name its calls are written with — to the import it came from:
/// `use App\Models\User;` binds `User` to `App.Models.User`.
pub(crate) fn import_bindings(tree: &tree_sitter::Tree, source: &str) -> super::ImportBindings {
    let mut out = super::ImportBindings::default();
    let mut cursor = tree.root_node().walk();
    let uses = tree
        .root_node()
        .named_children(&mut cursor)
        .filter(|n| n.kind() == "namespace_use_declaration" && !imports_no_type(*n, source));
    for node in uses {
        // BY THE NAME THE FILE KNOWS IT BY: `use Acme\DateTimeImmutable as
        // Ours;` binds `Ours`, and leaves `DateTimeImmutable` to the `use
        // DateTimeImmutable;` beside it — PHP's own class.
        for (known_as, full) in use_clauses(node, source) {
            let own = last_segment(&full).to_string();
            out.symbols.insert(known_as, (own, full.replace('\\', ".")));
        }
    }
    out
}

/// The class a written return type names, by its last segment: `?Node` and
/// `Node|null` are a `Node`; any other union, an intersection or nothing
/// names no one class. `self` and `static` are left for the caller, which
/// knows the class they are written in.
pub(crate) fn returned_class(written: &str) -> Option<String> {
    let one = the_one_type_written(written)?;
    let last = last_segment(one.trim_start_matches('\\'));
    (!last.is_empty() && last.starts_with(|c: char| c.is_alphabetic() || c == '_'))
        .then(|| last.to_string())
}

/// The one type a written return type names, as written: `?Node\Expr` and
/// `Node\Expr|null` are `Node\Expr`; another union or an intersection names
/// none.
fn the_one_type_written(written: &str) -> Option<&str> {
    let written = written.trim().trim_start_matches('?');
    if written.contains('&') {
        return None;
    }
    let mut named = written
        .split('|')
        .map(str::trim)
        .filter(|t| !t.eq_ignore_ascii_case("null"));
    let (Some(one), None) = (named.next(), named.next()) else {
        return None;
    };
    Some(one)
}

/// The types PHP itself names, which no class of the tree can be.
const BUILTIN_TYPES: &[&str] = &[
    "array", "bool", "callable", "false", "float", "int", "iterable", "mixed", "never", "null",
    "object", "string", "true", "void",
];

/// Each function's return, by the WHOLE name of the class it names, as the
/// file's names resolve it: `(line, name, PhpParser.Builder.Function_)`.
///
/// PHP-Parser declares a `Function_` builder in `Builder\` and a `Function_`
/// node in `Node\Stmt\`. `createFunctionBuilder()` in `FunctionTest`,
/// `return new Function_($name);` under `namespace PhpParser\Builder;`,
/// builds the first; by its last segment it was either, and the 65 calls
/// the builder tests chain onto one — `->addStmts([…])->getNode()` — were
/// named nowhere. `return $this;` and `: static` are the class the method is
/// written in; a trait's are the class using it, which the trait does not
/// name, and give no row.
pub(crate) fn collect_whole_returns(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, String, String)> {
    let names = FileNames::of(tree, source);
    let mut found = Vec::new();
    super::walk_tree(tree.root_node(), &mut |node| {
        if !FUNCTION_NODE_KINDS.contains(&node.kind()) {
            return;
        }
        let (Some(name), Some(whole)) = (
            node.child_by_field_name("name"),
            whole_return(node, source, &names),
        ) else {
            return;
        };
        found.push((
            node.start_position().row as u32 + 1,
            node_text(name, source).to_string(),
            whole,
        ));
    });
    found
}

/// Each method whose every `return` is `return $this;`, or that is written
/// `: static` — the class of the object it is called on: `(line, name,
/// "$this")`. `Declaration::setDocComment` in PHP-Parser's builders is one,
/// and `->setDocComment(…)->addStmt($method)` in `TraitTest` calls the
/// `addStmt` of what the chain was before it — the `Trait_` builder, which
/// declares its own — and not of `Declaration`, which only declares it
/// abstract and returns nothing a chain could go on from.
pub(crate) fn collect_this_handed_back(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, String, String)> {
    let mut found = Vec::new();
    super::walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "method_declaration" {
            return;
        }
        let hands_back = |returned: tree_sitter::Node, source: &str| {
            (returned.kind() == "variable_name" && node_text(returned, source) == "$this")
                .then(|| "$this".to_string())
        };
        let written_static = node
            .child_by_field_name("return_type")
            .is_some_and(|t| node_text(t, source).trim().eq_ignore_ascii_case("static"));
        let hands_this_back =
            written_static || what_every_return_builds_as(node, source, hands_back).is_some();
        let (Some(name), true) = (node.child_by_field_name("name"), hands_this_back) else {
            return;
        };
        found.push((
            node.start_position().row as u32 + 1,
            node_text(name, source).to_string(),
            "$this".to_string(),
        ));
    });
    found
}

/// Each method written without a body — `abstract`, or an interface's:
/// `(line, name, "abstract")`. What calling one returns is what its
/// overrides return, and nothing else.
pub(crate) fn collect_bodiless_methods(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, String, String)> {
    let mut found = Vec::new();
    super::walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "method_declaration" || node.child_by_field_name("body").is_some() {
            return;
        }
        if let Some(name) = node.child_by_field_name("name") {
            found.push((
                node.start_position().row as u32 + 1,
                node_text(name, source).to_string(),
                "abstract".to_string(),
            ));
        }
    });
    found
}

/// The whole name of the class one function returns: the type written, or
/// the class every `return` builds.
fn whole_return(function: tree_sitter::Node, source: &str, names: &FileNames) -> Option<String> {
    let written = match function.child_by_field_name("return_type") {
        Some(written) => the_one_type_written(node_text(written, source))?.to_string(),
        None => what_every_return_builds_as(function, source, class_a_return_writes)?,
    };
    if matches!(written.to_ascii_lowercase().as_str(), "self" | "static") {
        // A METHOD OF AN ANONYMOUS CLASS returns that class, which has no
        // name, and not the named class it is written in.
        let class = super::enclosing_named(
            function,
            &[
                "class_declaration",
                "interface_declaration",
                "enum_declaration",
                "anonymous_class",
            ],
        )
        .filter(|class| class.kind() != "anonymous_class")?;
        let own = node_text(class.child_by_field_name("name")?, source);
        return Some(
            names
                .under_the_namespace(own, class.start_byte())
                .replace('\\', "."),
        );
    }
    let builtin = BUILTIN_TYPES.contains(&written.to_ascii_lowercase().as_str());
    (!builtin && !written.is_empty()).then(|| names.whole_of(&written, function.start_byte()))
}

/// The class every `return` of a function without a return type builds:
/// `return new Builder\Use_($name);` is a `Use_`, and `return $this;` is
/// `self`, the class it is written in. A return of anything else, or none,
/// says nothing. A function nested in the body returns for itself.
pub(crate) fn what_every_return_builds(
    function: tree_sitter::Node,
    source: &str,
) -> Option<String> {
    what_every_return_builds_as(function, source, class_a_return_builds)
}

/// [`what_every_return_builds`], each class read by `read`.
fn what_every_return_builds_as(
    function: tree_sitter::Node,
    source: &str,
    read: fn(tree_sitter::Node, &str) -> Option<String>,
) -> Option<String> {
    let body = function.child_by_field_name("body")?;
    let mut built: Option<String> = None;
    let mut stack = vec![body];
    while let Some(node) = stack.pop() {
        match node.kind() {
            "anonymous_function"
            | "arrow_function"
            | "function_definition"
            | "method_declaration"
            | "class_declaration"
            | "anonymous_class" => continue,
            "return_statement" => {
                let returned = node.named_child(0)?;
                let class = read(returned, source)?;
                if built.get_or_insert_with(|| class.clone()) != &class {
                    return None;
                }
                continue;
            }
            _ => {}
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    built
}

/// `new Use_(…)` is `Use_`, `new self` and `$this` are `self`.
fn class_a_return_builds(returned: tree_sitter::Node, source: &str) -> Option<String> {
    let written = class_a_return_writes(returned, source)?;
    Some(last_segment(written.trim_start_matches('\\')).to_string())
}

/// The class a `return` builds as written: `new Builder\Use_(…)` is
/// `Builder\Use_`, `new self`, `new static` and `$this` are `self`.
fn class_a_return_writes(returned: tree_sitter::Node, source: &str) -> Option<String> {
    match returned.kind() {
        "variable_name" => (node_text(returned, source) == "$this").then(|| "self".to_string()),
        "object_creation_expression" => {
            let mut cursor = returned.walk();
            let created = returned
                .named_children(&mut cursor)
                .find(|c| matches!(c.kind(), "name" | "qualified_name"))?;
            match node_text(created, source) {
                "self" | "static" => Some("self".to_string()),
                written => Some(written.to_string()),
            }
        }
        _ => None,
    }
}

/// Each `(line, name, type)` row's type under the name a `use` alias stands
/// for.
pub(crate) fn under_their_own_names(
    tree: &tree_sitter::Tree,
    source: &str,
    rows: &mut [(u32, String, String)],
) {
    let names = FileNames::of(tree, source);
    for row in rows.iter_mut() {
        row.2 = type_name(&row.2, &names.aliases);
    }
}

/// `$uuid = Uuid::fromString($s);`: the name, and the call whose result it
/// holds, over the callable it is written in. A construction is left to
/// [`collect_typed_names`], which names its class outright.
pub(crate) fn collect_bindings(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<super::rust_lang::Binding> {
    let mut found = Vec::new();
    super::walk_tree(tree.root_node(), &mut |node| {
        if node.kind() == "foreach_statement" {
            found.extend(what_a_loop_over_a_literal_binds(node, source));
            return;
        }
        if node.kind() != "assignment_expression" {
            return;
        }
        let (Some(left), Some(right)) = (
            node.child_by_field_name("left"),
            node.child_by_field_name("right"),
        ) else {
            return;
        };
        let called = the_name_a_call_ends_at(right);
        let (Some(called), true) = (called, left.kind() == "variable_name") else {
            return;
        };
        let Some((from, to)) = super::enclosing_region(node, CALLABLE_KINDS) else {
            return;
        };
        found.push(super::rust_lang::Binding {
            from,
            to,
            name: node_text(left, source).trim_start_matches('$').to_string(),
            line: node.start_position().row as u32 + 1,
            produced_by: last_segment(node_text(called, source)).to_string(),
            from_a_call: true,
        });
    });
    found
}

/// The name a call is written with: `fromString` in `Uuid::fromString($s)`.
fn the_name_a_call_ends_at(call: tree_sitter::Node) -> Option<tree_sitter::Node> {
    match call.kind() {
        "member_call_expression" | "nullsafe_member_call_expression" | "scoped_call_expression" => {
            call.child_by_field_name("name")
        }
        "function_call_expression" => call.child_by_field_name("function"),
        _ => None,
    }
}

/// `foreach ($uuids as $uuid)` in ramsey-uuid's `UuidTest`, over `$uuids =
/// [Uuid::fromString($string), Uuid::fromBytes($bytes), …]` written above:
/// `$uuid` holds what one of those calls returns. One binding per element,
/// over the loop's body, each on its element's line — above the region it
/// holds in, which is how the resolver tells them from a name assigned
/// twice, and holds them to agree. An element that is not a call, or a
/// literal assigned twice, binds nothing.
fn what_a_loop_over_a_literal_binds(
    node: tree_sitter::Node,
    source: &str,
) -> Vec<super::rust_lang::Binding> {
    let (Some(iterated), Some(value), Some(body)) = (
        node.named_child(0),
        node.named_child(1),
        node.child_by_field_name("body"),
    ) else {
        return Vec::new();
    };
    let literal = (iterated.kind() == "variable_name" && value.kind() == "variable_name")
        .then(|| super::enclosing_named(node, CALLABLE_KINDS))
        .flatten()
        .and_then(|callable| what_a_local_holds(callable, node_text(iterated, source), source))
        .filter(|held| held.kind() == "array_creation_expression");
    let name = node_text(value, source);
    // `$it = $it->leaf();` IN THE BODY: from there `$it` holds something
    // else, and the loop's binding, the narrowest, would still win. A loop
    // variable the body writes binds nothing, as a local assigned twice.
    let (Some(literal), false) = (literal, writes_the_variable(body, name, source)) else {
        return Vec::new();
    };
    let (from, to) = (
        body.start_position().row as u32 + 1,
        body.end_position().row as u32 + 1,
    );
    let name = name.trim_start_matches('$');
    let mut cursor = literal.walk();
    let elements: Option<Vec<super::rust_lang::Binding>> = literal
        .named_children(&mut cursor)
        .map(|element| {
            let last = element.named_child_count().saturating_sub(1) as u32;
            let call = element.named_child(last)?;
            let line = call.start_position().row as u32 + 1;
            (line < from).then_some(())?;
            let named = the_name_a_call_ends_at(call).or_else(|| the_class_built(call, source))?;
            Some(super::rust_lang::Binding {
                from,
                to,
                name: name.to_string(),
                line,
                produced_by: last_segment(node_text(named, source).trim_start_matches('\\'))
                    .to_string(),
                from_a_call: true,
            })
        })
        .collect();
    elements.unwrap_or_default()
}

/// The class `new FnTokenEmulator()` builds, as written; none for `new
/// self`, `new static` or an anonymous class.
fn the_class_built<'t>(
    creation: tree_sitter::Node<'t>,
    source: &str,
) -> Option<tree_sitter::Node<'t>> {
    if creation.kind() != "object_creation_expression" {
        return None;
    }
    let mut cursor = creation.walk();
    let created = creation
        .named_children(&mut cursor)
        .find(|c| matches!(c.kind(), "name" | "qualified_name"))?;
    (!matches!(node_text(created, source), "self" | "static")).then_some(created)
}

/// Does anything in `body` write `variable` (`$it`): an assignment of any
/// kind — `=`, `+=`, `= &` — or a `foreach … as $it`, by value or by
/// reference?
fn writes_the_variable(body: tree_sitter::Node, variable: &str, source: &str) -> bool {
    let mut stack = vec![body];
    while let Some(node) = stack.pop() {
        let assigned = node.kind().ends_with("assignment_expression")
            && node
                .child_by_field_name("left")
                .is_some_and(|left| node_text(left, source) == variable);
        if assigned || a_loop_binding(node, variable, source) {
            return true;
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    false
}

/// `foreach ($xs as $it)`, `as $k => $it` or `as &$it`: a loop that binds
/// `variable` itself.
fn a_loop_binding(node: tree_sitter::Node, variable: &str, source: &str) -> bool {
    if node.kind() != "foreach_statement" {
        return false;
    }
    let mut cursor = node.walk();
    let bound: Vec<tree_sitter::Node> = node.named_children(&mut cursor).collect();
    let mut stack: Vec<tree_sitter::Node> = bound
        .get(1..bound.len().saturating_sub(1))
        .unwrap_or_default()
        .to_vec();
    while let Some(n) = stack.pop() {
        if n.kind() == "variable_name" && node_text(n, source) == variable {
            return true;
        }
        let mut inner = n.walk();
        stack.extend(n.named_children(&mut inner));
    }
    false
}

/// The callables a parameter or a local holds in.
const CALLABLE_KINDS: &[&str] = &[
    "function_definition",
    "method_declaration",
    "anonymous_function",
    "arrow_function",
];

/// The class a written type names, by its last segment; `None` for a scalar,
/// a union or an intersection, which name no one class.
fn class_of_type(written: tree_sitter::Node, source: &str) -> Option<String> {
    if !matches!(written.kind(), "named_type" | "optional_type") {
        return None;
    }
    let text = node_text(written, source).trim_start_matches('?');
    let last = last_segment(text.trim_start_matches('\\'));
    (!last.is_empty() && last.starts_with(|c: char| c.is_alphabetic() || c == '_'))
        .then(|| last.to_string())
}

/// Every name whose class the source writes, with the lines it holds in:
/// `(start, end, name, class)`, the class under the name an alias stands
/// for. A typed parameter holds in its callable —
/// `function close(HandlerInterface $handler)` — and a local holds in its
/// callable from `$handler = new StreamHandler(…)`.
pub(crate) fn collect_typed_names(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, u32, String, String)> {
    let mut found = Vec::new();
    super::walk_tree(tree.root_node(), &mut |node| {
        let typed = match node.kind() {
            "simple_parameter" | "property_promotion_parameter" | "variadic_parameter" => node
                .child_by_field_name("type")
                .and_then(|w| class_of_type(w, source))
                .zip(node.child_by_field_name("name")),
            "assignment_expression" => constructed(node, source)
                .or_else(|| coalesced(node, source))
                .or_else(|| cloned(node, source)),
            "catch_clause" => the_one_class_caught(node)
                .and_then(|w| class_of_type(w, source))
                .zip(node.child_by_field_name("name")),
            _ => None,
        };
        let Some((class, name)) = typed else { return };
        let Some((start, end)) = where_a_typed_name_holds(node) else {
            return;
        };
        let name = node_text(name, source).trim_start_matches('$').to_string();
        found.push((start, end, name, class));
    });
    found.extend(what_instanceof_narrows(tree, source));
    let names = FileNames::of(tree, source);
    for row in &mut found {
        row.3 = type_name(&row.3, &names.aliases);
    }
    found
}

/// The lines a name typed at `node` holds in: a `catch`'s block for what it
/// caught, the callable around it otherwise.
fn where_a_typed_name_holds(node: tree_sitter::Node) -> Option<(u32, u32)> {
    if node.kind() == "catch_clause" {
        let body = node.child_by_field_name("body")?;
        return Some((
            body.start_position().row as u32 + 1,
            body.end_position().row as u32 + 1,
        ));
    }
    super::enclosing_region(node, CALLABLE_KINDS)
}

/// The one class `catch (Error $e)` catches; none for `catch (A | B $e)`.
fn the_one_class_caught(clause: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let caught = clause.child_by_field_name("type")?;
    if caught.kind() != "type_list" {
        return Some(caught);
    }
    match caught.named_child_count() {
        1 => caught.named_child(0),
        _ => None,
    }
}

/// The names [`collect_typed_names`] types, over the same lines, each with
/// its class WHOLE: `Scalar\String_ $node` in PHP-Parser's `Standard`
/// printer is `(…, node, PhpParser.Node.Scalar.String_)`, where the short
/// row's `String_` is also `Node\Expr\Cast\String_`; `catch (Error $e)` in
/// `ParserAbstract` is `PhpParser.Error`, not `Node\Expr\Error`.
pub(crate) fn collect_whole_typed_names(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, u32, String, String)> {
    let names = FileNames::of(tree, source);
    let mut found = Vec::new();
    super::walk_tree(tree.root_node(), &mut |node| {
        let typed = match node.kind() {
            "simple_parameter" | "property_promotion_parameter" | "variadic_parameter" => node
                .child_by_field_name("type")
                .and_then(|w| a_whole_written_type(w, source, &names))
                .zip(node.child_by_field_name("name")),
            "catch_clause" => the_one_class_caught(node)
                .and_then(|w| a_whole_written_type(w, source, &names))
                .zip(node.child_by_field_name("name")),
            _ => None,
        };
        let Some((whole, name)) = typed else { return };
        let Some((start, end)) = where_a_typed_name_holds(node) else {
            return;
        };
        if rebound_where_it_holds(node, node_text(name, source), source) {
            return;
        }
        let name = node_text(name, source).trim_start_matches('$').to_string();
        found.push((start, end, name, whole));
    });
    found
}

/// Is `variable` assigned where the name typed at `node` holds, or named by
/// a callable nested there? `function p(Scalar\String_ $node) { $node = new
/// Cast\String_(); … }` holds the other class after the assignment, and
/// `array_map(function ($node) { … }, $xs)` a parameter of its own.
fn rebound_where_it_holds(node: tree_sitter::Node, variable: &str, source: &str) -> bool {
    let region = if node.kind() == "catch_clause" {
        node.child_by_field_name("body")
    } else {
        super::enclosing_named(node, CALLABLE_KINDS).and_then(|c| c.child_by_field_name("body"))
    };
    let Some(region) = region else {
        return true;
    };
    if writes_the_variable(region, variable, source) {
        return true;
    }
    let mut nested = false;
    super::walk_tree(region, &mut |n| {
        nested |= CALLABLE_KINDS.contains(&n.kind()) && node_text(n, source).contains(variable);
    });
    nested
}

/// A written type's one class, whole: `?Scalar\String_` under `use
/// PhpParser\Node\Scalar;` is `PhpParser.Node.Scalar.String_`. `None` for a
/// type PHP names itself, `self`, a union or an intersection.
fn a_whole_written_type(
    written: tree_sitter::Node,
    source: &str,
    names: &FileNames,
) -> Option<String> {
    class_of_type(written, source)?;
    let text = node_text(written, source).trim_start_matches('?');
    let builtin = BUILTIN_TYPES.contains(&text.to_ascii_lowercase().as_str())
        || matches!(
            text.to_ascii_lowercase().as_str(),
            "self" | "static" | "parent"
        );
    (!builtin).then(|| names.whole_of(text, written.start_byte()))
}

/// `if ($node instanceof Node) { $node->getType(); }`: inside the block,
/// `$node` is a `Node`, whatever it held before. The row covers the block
/// only, and the narrowest row wins, as TypeScript's does.
fn what_instanceof_narrows(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, u32, String, String)> {
    let mut found = Vec::new();
    super::walk_tree(tree.root_node(), &mut |node| {
        let narrowed = match node.kind() {
            "if_statement" => what_an_if_narrows(node, source),
            "expression_statement" => what_an_assertion_narrows(node, source),
            _ => None,
        };
        found.extend(narrowed);
    });
    found
}

/// `if ($node instanceof Node) { … }`: `$node` is a `Node` over the block.
///
/// And where the test is the first of the conditions `&&` joins — `if ($prop
/// instanceof PropertyItem && $name === $prop->name->toString())` in
/// PHP-Parser's `ClassLike` — over the conditions after it too, which PHP
/// only reaches once it held: from the line the `if` starts on.
fn what_an_if_narrows(node: tree_sitter::Node, source: &str) -> Option<(u32, u32, String, String)> {
    let block = node.child_by_field_name("body")?;
    let condition = node.child_by_field_name("condition")?;
    let (from, (name, class)) = match an_instanceof_test(condition, source) {
        Some(test) => (block.start_position().row, test),
        None => (
            node.start_position().row,
            the_first_of_the_conditions(condition, source)?,
        ),
    };
    Some((
        from as u32 + 1,
        block.end_position().row as u32 + 1,
        name,
        class,
    ))
}

/// The `instanceof` test the leftmost of a chain of `&&` is.
fn the_first_of_the_conditions(
    condition: tree_sitter::Node,
    source: &str,
) -> Option<(String, String)> {
    let mut at = match condition.kind() {
        "parenthesized_expression" => condition.named_child(0)?,
        _ => condition,
    };
    let mut joined = false;
    while at.kind() == "binary_expression"
        && matches!(
            at.child_by_field_name("operator")
                .map(|o| node_text(o, source)),
            Some("&&" | "and")
        )
    {
        joined = true;
        at = at.child_by_field_name("left")?;
    }
    joined.then(|| an_instanceof_test(at, source)).flatten()
}

/// `assert($fields instanceof Rfc4122\FieldsInterface);` in ramsey-uuid's
/// `LazyUuidFromString`, after `$fields = $instance->getFields()` filled it
/// with the wider `FieldsInterface`: from the assertion to the end of its
/// block, `$fields` is the class asserted — PHP stops there otherwise.
fn what_an_assertion_narrows(
    node: tree_sitter::Node,
    source: &str,
) -> Option<(u32, u32, String, String)> {
    let call = node.named_child(0)?;
    let function = call.child_by_field_name("function")?;
    if call.kind() != "function_call_expression"
        || !node_text(function, source)
            .trim_start_matches('\\')
            .eq_ignore_ascii_case("assert")
    {
        return None;
    }
    let first = call.child_by_field_name("arguments")?.named_child(0)?;
    let (name, class) = an_instanceof_test(first.named_child(0)?, source)?;
    Some((
        node.start_position().row as u32 + 1,
        node.parent()?.end_position().row as u32 + 1,
        name,
        class,
    ))
}

/// `($x instanceof Foo\Bar)`: the variable, and the class by its last
/// segment.
fn an_instanceof_test(condition: tree_sitter::Node, source: &str) -> Option<(String, String)> {
    let test = match condition.kind() {
        "parenthesized_expression" => condition.named_child(0)?,
        _ => condition,
    };
    let operator = test.child_by_field_name("operator")?;
    let (left, right) = (
        test.child_by_field_name("left")?,
        test.child_by_field_name("right")?,
    );
    (test.kind() == "binary_expression"
        && node_text(operator, source) == "instanceof"
        && left.kind() == "variable_name"
        && matches!(right.kind(), "name" | "qualified_name"))
    .then(|| {
        (
            node_text(left, source).trim_start_matches('$').to_string(),
            last_segment(node_text(right, source).trim_start_matches('\\')).to_string(),
        )
    })
}

/// `$b = new Billing(…)`: the class and the variable it fills.
fn constructed<'t>(
    assignment: tree_sitter::Node<'t>,
    source: &str,
) -> Option<(String, tree_sitter::Node<'t>)> {
    let left = assignment.child_by_field_name("left")?;
    let right = assignment.child_by_field_name("right")?;
    if left.kind() != "variable_name" || right.kind() != "object_creation_expression" {
        return None;
    }
    let mut cursor = right.walk();
    let created = right
        .named_children(&mut cursor)
        .find(|c| matches!(c.kind(), "name" | "qualified_name"))?;
    let class = match node_text(created, source) {
        // `$handler = new static()` holds the class it is written in.
        "self" | "static" => owning_type(right, source)?,
        written => last_segment(written.trim_start_matches('\\')).to_string(),
    };
    Some((class, left))
}

/// `$node = clone $origNode;` in PHP-Parser's `CloningVisitor::enterNode(Node
/// $origNode)`: a clone is an object of the class it was cloned from, here
/// the class the parameter is written with.
fn cloned<'t>(
    assignment: tree_sitter::Node<'t>,
    source: &str,
) -> Option<(String, tree_sitter::Node<'t>)> {
    let left = assignment.child_by_field_name("left")?;
    let right = assignment.child_by_field_name("right")?;
    if left.kind() != "variable_name" || right.kind() != "clone_expression" {
        return None;
    }
    let class =
        arrays::the_typed_parameter_passed(right.named_child(0)?, "simple_parameter", source)?;
    Some((class, left))
}

/// `$instance = ($this->unwrapped ?? $this->unwrap());`: the class both
/// sides are declared with, and the variable it fills.
fn coalesced<'t>(
    assignment: tree_sitter::Node<'t>,
    source: &str,
) -> Option<(String, tree_sitter::Node<'t>)> {
    let left = assignment.child_by_field_name("left")?;
    if left.kind() != "variable_name" {
        return None;
    }
    let class = what_a_coalesce_holds(assignment.child_by_field_name("right")?, source)?;
    Some((class, left))
}

/// The class a `??` holds, where the class it is written in declares both
/// sides with it: in ramsey-uuid's `LazyUuidFromString`,
/// `$this->unwrapped ?? $this->unwrap()` is a `?UuidInterface` property or
/// what a method returning `UuidInterface` returns — a `UuidInterface`
/// whichever side PHP takes. A side of any other shape, or two classes, says
/// nothing.
fn what_a_coalesce_holds(node: tree_sitter::Node, source: &str) -> Option<String> {
    let test = match node.kind() {
        "parenthesized_expression" => node.named_child(0)?,
        _ => node,
    };
    let operator = test.child_by_field_name("operator")?;
    if test.kind() != "binary_expression" || node_text(operator, source) != "??" {
        return None;
    }
    let class = super::enclosing_named(test, &["class_declaration", "trait_declaration"])?;
    let left = declared_class_of(test.child_by_field_name("left")?, class, source)?;
    let right = declared_class_of(test.child_by_field_name("right")?, class, source)?;
    // `self` and `static` name the class a method is written in, not one
    // the two sides could be compared by.
    (left == right && !matches!(left.as_str(), "self" | "static" | "parent")).then_some(left)
}

/// What `$this->name` or `$this->name()` is declared with in `class`: the
/// type its property is written with, or the type its method returns.
fn declared_class_of(
    side: tree_sitter::Node,
    class: tree_sitter::Node,
    source: &str,
) -> Option<String> {
    let member = match side.kind() {
        "member_access_expression" => "property_declaration",
        "member_call_expression" => "method_declaration",
        _ => return None,
    };
    if node_text(side.child_by_field_name("object")?, source) != "$this" {
        return None;
    }
    let name = node_text(side.child_by_field_name("name")?, source);
    let body = class.child_by_field_name("body")?;
    let mut cursor = body.walk();
    let declared = body
        .named_children(&mut cursor)
        .find_map(|d| (d.kind() == member).then(|| the_type_declared_for(d, name, source))?);
    declared
}

/// The type a property declaration writes for `$name`, or a method
/// declaration named `name` returns.
fn the_type_declared_for(
    declaration: tree_sitter::Node,
    name: &str,
    source: &str,
) -> Option<String> {
    let (named, written) = if declaration.kind() == "method_declaration" {
        (
            node_text(declaration.child_by_field_name("name")?, source).to_string(),
            declaration.child_by_field_name("return_type")?,
        )
    } else {
        let mut cursor = declaration.walk();
        let element = declaration
            .named_children(&mut cursor)
            .find(|c| c.kind() == "property_element")?;
        let variable = element.named_child(0)?;
        (
            node_text(variable, source)
                .trim_start_matches('$')
                .to_string(),
            declaration.child_by_field_name("type")?,
        )
    };
    (named == name)
        .then(|| class_of_type(written, source))
        .flatten()
}

/// A closure a class keeps in an array one of its properties holds:
/// `$this->reduceCallbacks = [1 => static function ($self, $stackPos) {…}]`
/// in PHP-Parser's generated `Php8`, by the lines it spans and the names of
/// its parameters.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct KeptClosure {
    /// The class that keeps it.
    pub class: String,
    /// The property holding the array.
    pub property: String,
    /// First line of the closure.
    pub from: u32,
    /// Last line of the closure.
    pub to: u32,
    /// Its parameters' names, without their `$`, in order.
    pub parameters: Vec<String>,
}

/// A call of an element of an array a property holds: in PHP-Parser's
/// `ParserAbstract::doParse`, `$callback($this, $stackPos)` after
/// `$reduceCallbacks = $this->reduceCallbacks;` and `$callback =
/// $reduceCallbacks[$rule];`.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ElementCall {
    /// The class the call is written in.
    pub class: String,
    /// The property holding the array.
    pub property: String,
    /// Each argument's class where the source decides it — `$this` is the
    /// class the call is written in — and `None` otherwise.
    pub arguments: Vec<Option<String>>,
    /// The caller the call's edge names: `ParserAbstract::doParse`, or the
    /// closure the call is written in.
    #[serde(default)]
    pub caller: String,
    /// Whether nothing but their one assignment writes the locals the call
    /// reads its callable through, and the call is in no trait: what a
    /// closed holder needs of its site (`crate::closed_holder`).
    #[serde(default)]
    pub closed: bool,
}

/// One write of a property, as a closed holder reads it: PHP-Parser's
/// `Php8::initReduceCallbacks` writes `$this->reduceCallbacks = [0 =>
/// static function ($self, $stackPos) {…}, …]`, and nothing else writes it.
/// See `crate::closed_holder`.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct HolderWrite {
    /// The class of the `$this` written, `None` where the object written is
    /// another, or `$this` in a trait, an anonymous class or a closure.
    pub class: Option<String>,
    /// The property written, `None` where its name is computed.
    pub property: Option<String>,
    /// The class the write is written in, `None` in a closure, a trait, an
    /// anonymous class or outside any class: where a `private` or
    /// `protected` property may be written from.
    #[serde(default)]
    pub written_in: Option<String>,
    /// The closures of the array literal written whole, each by its entity's
    /// name; `None` for every other write — `array_merge(…)`, a parameter,
    /// a reference, an element, `unset`, a string or an array callable.
    pub members: Option<Vec<String>>,
}

/// Every closure a class keeps in an array literal it puts in one of its
/// own properties.
pub(crate) fn collect_kept_closures(tree: &tree_sitter::Tree, source: &str) -> Vec<KeptClosure> {
    let mut found = Vec::new();
    super::walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "assignment_expression" {
            return;
        }
        let (Some(left), Some(right)) = (
            node.child_by_field_name("left"),
            node.child_by_field_name("right"),
        ) else {
            return;
        };
        let (Some(property), Some(class), "array_creation_expression") = (
            a_property_of_this(left, source),
            owning_type(node, source),
            right.kind(),
        ) else {
            return;
        };
        let mut cursor = right.walk();
        for element in right.named_children(&mut cursor) {
            let last = element.named_child_count().saturating_sub(1) as u32;
            let closure = element.named_child(last);
            found.extend(closure.and_then(|c| a_kept_closure(c, &class, &property, source)));
        }
    });
    found
}

/// One element of the array, where it is a closure.
fn a_kept_closure(
    closure: tree_sitter::Node,
    class: &str,
    property: &str,
    source: &str,
) -> Option<KeptClosure> {
    if closure.kind() != "anonymous_function" {
        return None;
    }
    let list = closure.child_by_field_name("parameters")?;
    let mut cursor = list.walk();
    let parameters = list
        .named_children(&mut cursor)
        .filter_map(|p| p.child_by_field_name("name"))
        .map(|name| node_text(name, source).trim_start_matches('$').to_string())
        .collect();
    Some(KeptClosure {
        class: class.to_string(),
        property: property.to_string(),
        from: closure.start_position().row as u32 + 1,
        to: closure.end_position().row as u32 + 1,
        parameters,
    })
}

/// `$this->name`: the name.
fn a_property_of_this(node: tree_sitter::Node, source: &str) -> Option<String> {
    (node.kind() == "member_access_expression"
        && node_text(node.child_by_field_name("object")?, source) == "$this")
        .then(|| node.child_by_field_name("name"))
        .flatten()
        .map(|name| node_text(name, source).to_string())
}

/// The closures of a file by node id, under their entities' names, and the
/// caller of each call of a variable, by the call's node id: the walk the
/// extractor makes, made again.
fn closure_names_and_callers(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
) -> (HashMap<usize, String>, HashMap<usize, String>) {
    let mut scopes = crate::parser::ScopeTracker::new(
        source,
        file_path,
        FUNCTION_NODE_KINDS,
        "name",
        SCOPE_KINDS,
    );
    let mut open = OpenCallables::default();
    let (mut names, mut callers) = (HashMap::new(), HashMap::new());
    crate::parser::walk_tree_scoped(tree.root_node(), &mut scopes, &mut |node, scopes| {
        if let Some(closure) = open.enter(node, source, file_path, scopes) {
            names.insert(node.id(), closure.qualified.clone());
        }
        if node.kind() == "function_call_expression" {
            callers.insert(node.id(), the_caller(node, file_path, scopes, &open));
        }
    });
    (names, callers)
}

/// What a file says of the closures it keeps: see [`collect_closure_facts`].
pub(crate) type ClosureFacts = (
    Vec<ElementCall>,
    Vec<HolderWrite>,
    Vec<(String, String, bool)>,
);

/// Every call of a variable holding an element of an array one of the
/// class's own properties holds, read straight from the property or from a
/// local copy of it; every write of a property a closed holder reads; and
/// every property declared, with whether it is `private` or `protected`.
pub(crate) fn collect_closure_facts(
    tree: &tree_sitter::Tree,
    source: &str,
    file_path: &str,
) -> ClosureFacts {
    let (names, callers) = closure_names_and_callers(tree, source, file_path);
    let (mut calls, mut writes, mut hidden) = (Vec::new(), Vec::new(), Vec::new());
    super::walk_tree(tree.root_node(), &mut |node| {
        calls.extend(an_element_call(node, source, &callers));
        writes.extend(holder_writes_at(node, source, &names));
        hidden.extend(declared_properties_at(node, source));
    });
    (calls, writes, hidden)
}

/// The call `node` writes, where it calls an element of a property's array.
fn an_element_call(
    node: tree_sitter::Node,
    source: &str,
    callers: &HashMap<usize, String>,
) -> Option<ElementCall> {
    let function = node.child_by_field_name("function")?;
    if node.kind() != "function_call_expression" || function.kind() != "variable_name" {
        return None;
    }
    let callable = super::enclosing_named(node, CALLABLE_KINDS)?;
    let variable = node_text(function, source);
    let element = what_a_local_holds(callable, variable, source)?;
    if element.kind() != "subscript_expression" {
        return None;
    }
    let array = element.named_child(0)?;
    let local = (array.kind() == "variable_name").then(|| node_text(array, source));
    let property = a_property_of_this(array, source).or_else(|| {
        local
            .and_then(|local| what_a_local_holds(callable, local, source))
            .and_then(|held| a_property_of_this(held, source))
    })?;
    let class = owning_type(node, source)?;
    let closed = written_only_by_its_assignment(callable, variable, source, false)
        && local.is_none_or(|local| written_only_by_its_assignment(callable, local, source, true))
        && super::enclosing_named(node, &["trait_declaration"]).is_none();
    let list = node.child_by_field_name("arguments")?;
    let mut cursor = list.walk();
    let arguments = list
        .named_children(&mut cursor)
        .map(|argument| {
            argument
                .named_child(0)
                .filter(|value| node_text(*value, source) == "$this")
                .map(|_| class.clone())
        })
        .collect();
    Some(ElementCall {
        class,
        property,
        arguments,
        caller: callers.get(&node.id()).cloned().unwrap_or_default(),
        closed,
    })
}

/// Whether nothing in `callable` writes `variable` but its one assignment:
/// no `&`, no `foreach` or `list()` binding it, no element of it written,
/// no parameter, `global` or `static` of its name, no `$$name`. An ARRAY
/// passed to a call may be written by it — `sort($callbacks)`, by
/// reference — and is refused too.
fn written_only_by_its_assignment(
    callable: tree_sitter::Node,
    variable: &str,
    source: &str,
    array: bool,
) -> bool {
    let mut stack = vec![callable];
    while let Some(node) = stack.pop() {
        if a_write_besides_an_assignment(node, variable, source)
            || (array && passed_to_a_call(node, variable, source))
        {
            return false;
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    true
}

/// Whether `node` writes `variable` otherwise than by `$variable = …`.
fn a_write_besides_an_assignment(node: tree_sitter::Node, variable: &str, source: &str) -> bool {
    let is = |field: &str| {
        node.child_by_field_name(field)
            .is_some_and(|n| node_text(n, source) == variable)
    };
    match node.kind() {
        "dynamic_variable_name" => true,
        "by_ref" => node_text(node, source).trim_start_matches('&').trim() == variable,
        "simple_parameter" | "variadic_parameter" | "static_variable_declaration" => is("name"),
        "reference_assignment_expression" => is("left") || is("right"),
        "augmented_assignment_expression" | "assignment_expression" => {
            an_element_or_compound_write(node, variable, source)
        }
        "update_expression" | "list_literal" | "global_declaration" | "foreach_statement" => {
            a_variable_in(node, variable, source)
        }
        // `extract($vars)` and `parse_str($query)` write locals whose
        // names are data: `['callback' => 'Helper::srun']` replaces it.
        "function_call_expression" => node.child_by_field_name("function").is_some_and(|f| {
            matches!(
                node_text(f, source).trim_start_matches('\\'),
                "extract" | "parse_str"
            )
        }),
        _ => false,
    }
}

/// `$callbacks[1] = …` or `$callbacks .= …`: a write of `$callbacks` that
/// is not its assignment whole.
fn an_element_or_compound_write(node: tree_sitter::Node, variable: &str, source: &str) -> bool {
    let Some(left) = node.child_by_field_name("left") else {
        return false;
    };
    let not_whole = left.kind() != "variable_name" || node.kind() != "assignment_expression";
    not_whole && node_text(the_base_of_an_element(left), source) == variable
}

/// `$callbacks` for `$callbacks[1][2]`; any other node is itself.
fn the_base_of_an_element(mut node: tree_sitter::Node) -> tree_sitter::Node {
    while node.kind() == "subscript_expression" {
        match node.named_child(0) {
            Some(base) => node = base,
            None => break,
        }
    }
    node
}

/// Whether the variable is written anywhere under `node` but in the
/// iterable of a `foreach`, which it only reads.
fn a_variable_in(node: tree_sitter::Node, variable: &str, source: &str) -> bool {
    let skipped = (node.kind() == "foreach_statement")
        .then(|| node.named_child(0))
        .flatten()
        .map(|iterable| iterable.id());
    let mut stack = vec![node];
    while let Some(at) = stack.pop() {
        if Some(at.id()) == skipped || (at.kind() == "compound_statement" && at.id() != node.id()) {
            continue;
        }
        if at.kind() == "variable_name" && node_text(at, source) == variable {
            return true;
        }
        let mut cursor = at.walk();
        stack.extend(at.named_children(&mut cursor));
    }
    false
}

/// Whether `node` is the argument list of a call that `variable` is handed
/// to, whole.
fn passed_to_a_call(node: tree_sitter::Node, variable: &str, source: &str) -> bool {
    if node.kind() != "arguments" {
        return false;
    }
    let mut cursor = node.walk();
    let found = node.named_children(&mut cursor).any(|argument| {
        argument
            .named_child(0)
            .is_some_and(|v| node_text(v, source) == variable)
    });
    found
}

/// The writes of a property `node` makes, as a closed holder reads them.
fn holder_writes_at(
    node: tree_sitter::Node,
    source: &str,
    names: &HashMap<usize, String>,
) -> Vec<HolderWrite> {
    match node.kind() {
        "assignment_expression"
        | "augmented_assignment_expression"
        | "reference_assignment_expression" => assigned_properties(node, source, names),
        "by_ref" | "update_expression" | "unset_statement" | "arguments" => {
            properties_handed_over(node, source)
        }
        "foreach_statement" if a_foreach_by_reference(node) => node
            .named_child(0)
            .into_iter()
            .filter_map(|iterable| a_property_written(iterable, source))
            .collect(),
        "property_promotion_parameter" => a_promoted_property(node, source).into_iter().collect(),
        "property_declaration" => defaults_written(node, source),
        _ => Vec::new(),
    }
}

/// `__construct(private array $callbacks)`: a property written from a
/// parameter.
fn a_promoted_property(node: tree_sitter::Node, source: &str) -> Option<HolderWrite> {
    let name = node.child_by_field_name("name")?;
    let class = owning_type_of_this(node, source)?;
    Some(HolderWrite {
        class: Some(class.clone()),
        property: Some(node_text(name, source).trim_start_matches('$').to_string()),
        written_in: Some(class),
        members: None,
    })
}

/// `(class, property, hidden)` for each property `node` declares in a
/// class, `hidden` where it is `private` or `protected`: `protected array
/// $reduceCallbacks;` in PHP-Parser's `ParserAbstract`, which `$node->$name
/// = …` in its `NodeTraverser` cannot write. A promoted constructor
/// parameter declares one too.
fn declared_properties_at(node: tree_sitter::Node, source: &str) -> Vec<(String, String, bool)> {
    let names: Vec<String> = match node.kind() {
        "property_declaration" => properties_of(node, source)
            .into_iter()
            .map(|(name, _)| name)
            .collect(),
        "property_promotion_parameter" => node
            .child_by_field_name("name")
            .map(|n| node_text(n, source).trim_start_matches('$').to_string())
            .into_iter()
            .collect(),
        _ => return Vec::new(),
    };
    let Some(class) = owning_type_of_this(node, source) else {
        return Vec::new();
    };
    let hidden = !matches!(visibility(node, source), Visibility::Public);
    names
        .into_iter()
        .map(|property| (class.clone(), property, hidden))
        .collect()
}

/// Each property a declaration names, with the value it is given by
/// default where it is given one, as written.
fn properties_of(node: tree_sitter::Node, source: &str) -> Vec<(String, Option<String>)> {
    let mut cursor = node.walk();
    let found = node
        .named_children(&mut cursor)
        .filter(|c| c.kind() == "property_element")
        .filter_map(|element| {
            let name = element
                .child_by_field_name("name")
                .or_else(|| element.named_child(0))?;
            let default = node_text(element, source)
                .split_once('=')
                .map(|(_, value)| value.trim().to_string());
            Some((
                node_text(name, source).trim_start_matches('$').to_string(),
                default,
            ))
        })
        .collect();
    found
}

/// A property's DEFAULT is a write of it: `protected array $callbacks =
/// ['Helper::srun'];` holds a string callable before any method writes the
/// property. `= []` and `= null` hold no callable and write nothing here.
fn defaults_written(node: tree_sitter::Node, source: &str) -> Vec<HolderWrite> {
    let written: Vec<String> = properties_of(node, source)
        .into_iter()
        .filter_map(|(property, default)| {
            default
                .filter(|v| !matches!(v.as_str(), "[]" | "array()" | "null" | "NULL"))
                .map(|_| property)
        })
        .collect();
    if written.is_empty() {
        return Vec::new();
    }
    let class = owning_type_of_this(node, source);
    written
        .into_iter()
        .map(|property| HolderWrite {
            class: class.clone(),
            property: Some(property),
            written_in: class.clone(),
            members: None,
        })
        .collect()
}

/// `foreach ($this->callbacks as &$callback)`, which writes what it walks.
fn a_foreach_by_reference(node: tree_sitter::Node) -> bool {
    let mut cursor = node.walk();
    let found = node.named_children(&mut cursor).skip(1).any(|c| {
        c.kind() == "by_ref"
            || (c.kind() == "pair" && c.named_child(1).is_some_and(|v| v.kind() == "by_ref"))
    });
    found
}

/// The properties an assignment writes: the one on its left, with the
/// closures it is given where it is `$this`'s and given an array literal of
/// closures whole; any written by a destructuring; and, for `$a = &$b->p`,
/// the one on its right.
fn assigned_properties(
    node: tree_sitter::Node,
    source: &str,
    names: &HashMap<usize, String>,
) -> Vec<HolderWrite> {
    let Some(left) = node.child_by_field_name("left") else {
        return Vec::new();
    };
    let target = the_base_of_an_element(left);
    let mut found: Vec<HolderWrite> = match a_property_written(target, source) {
        Some(write) => vec![given_whole(write, node, target.id() == left.id(), names)],
        None if matches!(left.kind(), "list_literal" | "array_creation_expression") => {
            properties_handed_over(left, source)
        }
        None => Vec::new(),
    };
    if node.kind() == "reference_assignment_expression" {
        let right = node.child_by_field_name("right");
        found.extend(right.and_then(|r| a_property_written(the_base_of_an_element(r), source)));
    }
    found
}

/// A write of `$this->name` with the closures it is given, where it is
/// given an array literal of closures whole by a plain `=`.
fn given_whole(
    mut write: HolderWrite,
    node: tree_sitter::Node,
    whole: bool,
    names: &HashMap<usize, String>,
) -> HolderWrite {
    let plain = whole && node.kind() == "assignment_expression";
    if plain && write.class.is_some() && write.property.is_some() {
        write.members = node
            .child_by_field_name("right")
            .and_then(|right| closures_of_a_literal(right, names));
    }
    write
}

/// Every property under `node`, written in a way no closed holder follows.
fn properties_handed_over(node: tree_sitter::Node, source: &str) -> Vec<HolderWrite> {
    let mut found = Vec::new();
    let mut stack = vec![node];
    while let Some(at) = stack.pop() {
        if let Some(write) = a_property_written(at, source) {
            found.push(write);
            continue;
        }
        // AN ARGUMENT IS HANDED OVER, NOT WHAT IT IS BUILT FROM:
        // `count($this->stack)` may write `stack`, `f($this->a->b)` may
        // write `b` but not `a`.
        if node.kind() == "arguments" && at.id() != node.id() && at.kind() != "argument" {
            continue;
        }
        let mut cursor = at.walk();
        stack.extend(at.named_children(&mut cursor));
    }
    found
}

/// `$this->name` or `$other->name` as a property written, no closures in
/// it yet; `None` where `node` is no property access.
fn a_property_written(node: tree_sitter::Node, source: &str) -> Option<HolderWrite> {
    if !matches!(
        node.kind(),
        "member_access_expression" | "nullsafe_member_access_expression"
    ) {
        return None;
    }
    let object = node.child_by_field_name("object")?;
    let property = node
        .child_by_field_name("name")
        .filter(|name| name.kind() == "name")
        .map(|name| node_text(name, source).to_string());
    let written_in = owning_type_of_this(node, source);
    let class = (node_text(object, source) == "$this")
        .then(|| written_in.clone())
        .flatten();
    Some(HolderWrite {
        class,
        property,
        written_in,
        members: None,
    })
}

/// The class `$this` is at `node`; `None` in a trait, whose `$this` is any
/// class using it, in an anonymous class, and in a closure, which
/// `Closure::bind` or `bindTo` — in the tree or in a library — may give
/// another `$this`: PHP-Parser's `NodeTraverserTest` reads a traverser's
/// `visitors` through `(function () { return $this->visitors; })->bindTo(
/// $traverser, NodeTraverser::class)`.
fn owning_type_of_this(node: tree_sitter::Node, source: &str) -> Option<String> {
    use crate::parser::parents::Up;
    let mut at = node.up();
    while let Some(current) = at {
        match current.kind() {
            "class_declaration" | "enum_declaration" => {
                let name = current.child_by_field_name("name")?;
                return Some(node_text(name, source).to_string());
            }
            "trait_declaration" | "anonymous_class" | "anonymous_function" | "arrow_function" => {
                return None
            }
            _ => at = current.up(),
        }
    }
    None
}

/// The closures an array literal holds, every element one or `null`, by
/// their entities' names: `[0 => null, 1 => static function ($self) {…},
/// 2 => fn () => …]`.
/// `None` where an element is anything else — `'strlen'`, `[$this, 'm']`,
/// `$this->m(...)`, `...$more` — or is taken by reference.
fn closures_of_a_literal(
    right: tree_sitter::Node,
    names: &HashMap<usize, String>,
) -> Option<Vec<String>> {
    if right.kind() != "array_creation_expression" {
        return None;
    }
    let mut cursor = right.walk();
    let elements: Vec<tree_sitter::Node> = right
        .named_children(&mut cursor)
        .filter(|e| e.kind() != "comment")
        .collect();
    elements
        .into_iter()
        .map(|element| {
            let mut inner = element.walk();
            let value = element
                .named_children(&mut inner)
                .filter(|c| c.kind() != "comment")
                .last()?;
            if element.kind() != "array_element_initializer" || value.kind() == "by_ref" {
                return None;
            }
            // `0 => null`: 170 of `Php8`'s rules reduce with nothing, and
            // `doParse` calls only `if ($callback !== null)`.
            if value.kind() == "null" {
                return Some(None);
            }
            names.get(&value.id()).cloned().map(Some)
        })
        .collect::<Option<Vec<Option<String>>>>()
        .map(|members| members.into_iter().flatten().collect())
}

/// What the one assignment to `variable` in `callable` puts there; `None`
/// where it is assigned twice, or never.
fn what_a_local_holds<'t>(
    callable: tree_sitter::Node<'t>,
    variable: &str,
    source: &str,
) -> Option<tree_sitter::Node<'t>> {
    let mut held = Vec::new();
    let mut stack = vec![callable];
    while let Some(node) = stack.pop() {
        let left = node.child_by_field_name("left");
        if node.kind() == "assignment_expression"
            && left.is_some_and(|l| node_text(l, source) == variable)
        {
            held.extend(node.child_by_field_name("right"));
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    match held.as_slice() {
        [one] => Some(*one),
        _ => None,
    }
}

/// The typed properties of each class, trait and enum: `(class, property,
/// its class)`, from a declaration — `private Formatter $formatter;` — or a
/// promoted constructor parameter — `public function __construct(private
/// User $user)`. `$this->user->notify()` is then `User`'s `notify`. A class
/// an alias names is written under its own name.
pub(crate) fn collect_fields(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    super::walk_tree(tree.root_node(), &mut |node| {
        let typed = match node.kind() {
            "property_declaration" if node.child_by_field_name("type").is_none() => {
                a_private_property_built_once(node, source)
                    .or_else(|| a_private_property_given_one_class(node, source))
            }
            "property_declaration" => node.child_by_field_name("type").and_then(|w| {
                let mut cursor = node.walk();
                let element = node
                    .named_children(&mut cursor)
                    .find(|c| c.kind() == "property_element")?;
                let mut inner = element.walk();
                let name = element
                    .named_children(&mut inner)
                    .find(|c| c.kind() == "variable_name")?;
                class_of_type(w, source).zip(Some(name))
            }),
            "property_promotion_parameter" => node
                .child_by_field_name("type")
                .and_then(|w| class_of_type(w, source))
                .zip(node.child_by_field_name("name")),
            _ => None,
        };
        let Some((class, name)) = typed else { return };
        let Some(owner) = owning_type(node, source) else {
            return;
        };
        let name = node_text(name, source).trim_start_matches('$').to_string();
        found.push((owner, name, class));
    });
    let names = FileNames::of(tree, source);
    for row in &mut found {
        row.2 = type_name(&row.2, &names.aliases);
    }
    found
}

/// `private $codec;` in ramsey-uuid's `TimestampFirstCombCodecTest`, which
/// writes no type and is filled once, `$this->codec = new
/// TimestampFirstCombCodec(…)` in `setUp`: the class built, and the
/// property's name. Only a `private` property, which no other class can
/// write, of a class that uses no trait, which could; and only where the
/// class assigns it that once — a second write of any kind, or a default
/// other than `null`, says nothing.
fn a_private_property_built_once<'t>(
    declaration: tree_sitter::Node<'t>,
    source: &str,
) -> Option<(String, tree_sitter::Node<'t>)> {
    let mut cursor = declaration.walk();
    let element = declaration
        .named_children(&mut cursor)
        .find(|c| c.kind() == "property_element")?;
    let name = element.named_child(0)?;
    let default = element.named_child(1).map(|d| node_text(d, source));
    if visibility(declaration, source) != Visibility::Private
        || !matches!(default, None | Some("null"))
    {
        return None;
    }
    let class = super::enclosing_named(declaration, &["class_declaration"])?;
    let property = node_text(name, source).trim_start_matches('$');
    let built = the_one_write_of(class, property, source)?;
    let (built_as, _) =
        constructed(built, source).or_else(|| constructed_into_a_property(built, source))?;
    Some((built_as, name))
}

/// `private $previous;` in PHP-Parser's `NodeConnectingVisitor`, written
/// `$this->previous = null;` in `beforeTraverse` and `$this->previous =
/// $node;` in `leaveNode(Node $node)`: whatever it holds that a call could
/// be made on is a `Node`. Only a `private` property of a class using no
/// trait, every write of which is `null`, a parameter written with that one
/// class and never assigned, or a construction of it.
fn a_private_property_given_one_class<'t>(
    declaration: tree_sitter::Node<'t>,
    source: &str,
) -> Option<(String, tree_sitter::Node<'t>)> {
    let mut cursor = declaration.walk();
    let element = declaration
        .named_children(&mut cursor)
        .find(|c| c.kind() == "property_element")?;
    let name = element.named_child(0)?;
    let default = element.named_child(1).map(|d| node_text(d, source));
    if visibility(declaration, source) != Visibility::Private
        || !matches!(default, None | Some("null"))
    {
        return None;
    }
    let class = super::enclosing_named(declaration, &["class_declaration"])?;
    let property = node_text(name, source).trim_start_matches('$');
    let mut given: Option<String> = None;
    for write in every_write_of(class, property, source)? {
        let right = write.child_by_field_name("right")?;
        if node_text(right, source).eq_ignore_ascii_case("null") {
            continue;
        }
        let one = arrays::the_class_a_value_is(right, source)?;
        if given.get_or_insert_with(|| one.clone()) != &one {
            return None;
        }
    }
    Some((given?, name))
}

/// Every plain assignment to `$this->property` in a class using no trait;
/// `None` where one is written any other way.
fn every_write_of<'t>(
    class: tree_sitter::Node<'t>,
    property: &str,
    source: &str,
) -> Option<Vec<tree_sitter::Node<'t>>> {
    let mut writes = Vec::new();
    let mut stack = vec![class];
    while let Some(node) = stack.pop() {
        if node.kind() == "use_declaration" {
            return None;
        }
        let written = node.kind().ends_with("assignment_expression")
            && node
                .child_by_field_name("left")
                .and_then(|left| a_property_of_this(left, source))
                .is_some_and(|name| name == property);
        if taken_where_it_may_be_written(node, property, source)
            || written_otherwise(node, property, source)
            || (written && node.kind() != "assignment_expression")
        {
            return None;
        }
        if written {
            writes.push(node);
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    Some(writes)
}

/// `$this->property` TAKEN BY REFERENCE, or passed to a function —
/// `preg_match($re, $s, $this->m)` writes what it is given — where it may
/// be written out of sight. A method it is passed to is given the object.
fn taken_where_it_may_be_written(node: tree_sitter::Node, property: &str, source: &str) -> bool {
    a_property_of_this(node, source).is_some_and(|name| name == property)
        && node.parent().is_some_and(|p| match p.kind() {
            "by_ref" | "reference_assignment_expression" => true,
            "argument" => p
                .parent()
                .and_then(|list| list.parent())
                .is_some_and(|call| call.kind() == "function_call_expression"),
            _ => false,
        })
}

/// `$c->previous = new Bad();` on another object of the class, which may be
/// the one `$this` is later, and `[$this->previous] = […]` or `foreach ($xs
/// as $this->previous)`, which write it through a pattern.
fn written_otherwise(node: tree_sitter::Node, property: &str, source: &str) -> bool {
    let named = matches!(
        node.kind(),
        "member_access_expression" | "nullsafe_member_access_expression"
    ) && node
        .child_by_field_name("name")
        .is_some_and(|n| node_text(n, source) == property);
    if !named {
        return false;
    }
    let on_this = node
        .child_by_field_name("object")
        .is_some_and(|o| node_text(o, source) == "$this");
    let assigned = node
        .parent()
        .is_some_and(|p| p.kind().ends_with("assignment_expression"));
    (!on_this && assigned) || (!assigned && arrays::written_into_by_a_pattern(node))
}

/// The one assignment to `$this->property` in a class using no trait;
/// `None` where it is written twice, written any other way, or never.
fn the_one_write_of<'t>(
    class: tree_sitter::Node<'t>,
    property: &str,
    source: &str,
) -> Option<tree_sitter::Node<'t>> {
    let mut writes = Vec::new();
    let mut stack = vec![class];
    while let Some(node) = stack.pop() {
        if node.kind() == "use_declaration" {
            return None;
        }
        let written = node
            .child_by_field_name("left")
            .and_then(|left| a_property_of_this(left, source))
            .is_some_and(|name| name == property);
        if written && node.kind().ends_with("assignment_expression") {
            writes.push(node);
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    match writes.as_slice() {
        [one] if one.kind() == "assignment_expression" => Some(*one),
        _ => None,
    }
}

/// `$this->codec = new StringCodec(…)`: the class, as [`constructed`]
/// reads one built into a variable.
fn constructed_into_a_property<'t>(
    assignment: tree_sitter::Node<'t>,
    source: &str,
) -> Option<(String, tree_sitter::Node<'t>)> {
    let left = assignment.child_by_field_name("left")?;
    let right = assignment.child_by_field_name("right")?;
    if right.kind() != "object_creation_expression" {
        return None;
    }
    let mut cursor = right.walk();
    let created = right
        .named_children(&mut cursor)
        .find(|c| matches!(c.kind(), "name" | "qualified_name"))?;
    let class = match node_text(created, source) {
        "self" | "static" => owning_type(right, source)?,
        written => last_segment(written.trim_start_matches('\\')).to_string(),
    };
    Some((class, left))
}

/// The class, trait or enum a member is declared in.
fn owning_type(node: tree_sitter::Node, source: &str) -> Option<String> {
    use crate::parser::parents::Up;
    let mut at = node.up();
    while let Some(current) = at {
        if matches!(
            current.kind(),
            "class_declaration" | "trait_declaration" | "enum_declaration"
        ) {
            let name = current.child_by_field_name("name")?;
            return Some(node_text(name, source).to_string());
        }
        at = current.up();
    }
    None
}

/// The aliases a file's top level gives classes: `class_alias(UseItem::class,
/// Stmt\UseUse::class);` in PHP-Parser's `Node/UseItem.php` is `(alias
/// PhpParser.Node.Stmt.UseUse, class PhpParser.Node.UseItem)`, both whole.
/// PHP-Parser keeps a stub of each old name in its own file, `class UseUse
/// extends \PhpParser\Node\UseItem {}` inside `if (false) { … }`, for tools
/// that read classes without running them; PHP never declares it, and `new
/// Stmt\UseUse(…)` builds a `UseItem`. Only a call written as a statement of
/// the file's top level, which runs whenever the file is loaded, and only
/// names written `X::class` or as a string.
pub(crate) fn collect_class_aliases(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(String, String)> {
    let names = FileNames::of(tree, source);
    let mut statements: Vec<tree_sitter::Node> = Vec::new();
    let mut cursor = tree.root_node().walk();
    for node in tree.root_node().named_children(&mut cursor) {
        match node.kind() {
            "namespace_definition" => {
                if let Some(body) = node.child_by_field_name("body") {
                    let mut inner = body.walk();
                    statements.extend(body.named_children(&mut inner));
                }
            }
            _ => statements.push(node),
        }
    }
    statements
        .into_iter()
        .filter(|s| s.kind() == "expression_statement")
        .filter_map(|s| a_class_alias(s.named_child(0)?, source, &names))
        .collect()
}

/// `class_alias(Original::class, Alias::class)`: the alias and the class,
/// both whole.
fn a_class_alias(
    call: tree_sitter::Node,
    source: &str,
    names: &FileNames,
) -> Option<(String, String)> {
    let function = call.child_by_field_name("function")?;
    if call.kind() != "function_call_expression"
        || !node_text(function, source)
            .trim_start_matches('\\')
            .eq_ignore_ascii_case("class_alias")
    {
        return None;
    }
    let arguments = call.child_by_field_name("arguments")?;
    let mut cursor = arguments.walk();
    let passed: Vec<tree_sitter::Node> = arguments.named_children(&mut cursor).collect();
    let [original, alias] = passed.get(..2)? else {
        return None;
    };
    Some((
        a_class_named(*alias, source, names)?,
        a_class_named(*original, source, names)?,
    ))
}

/// The class an argument names whole: `Stmt\UseUse::class` as the file's
/// names resolve it, or `'PhpParser\Node\UseItem'` as written.
fn a_class_named(argument: tree_sitter::Node, source: &str, names: &FileNames) -> Option<String> {
    let value = argument.named_child(0)?;
    match value.kind() {
        "class_constant_access_expression" => {
            let (class, constant) = (value.named_child(0)?, value.named_child(1)?);
            (node_text(constant, source).eq_ignore_ascii_case("class")
                && matches!(class.kind(), "name" | "qualified_name"))
            .then(|| names.whole(class, source))
        }
        "string" | "encapsed_string" => {
            let text = node_text(value, source).trim_matches(['\'', '"']);
            let plain = !text.is_empty()
                && text
                    .chars()
                    .all(|c| c.is_alphanumeric() || c == '_' || c == '\\');
            plain.then(|| {
                text.trim_start_matches('\\')
                    .replace("\\\\", "\\")
                    .replace('\\', ".")
            })
        }
        _ => None,
    }
}

/// Each type declared under a condition, or inside a function: `(line, name,
/// "conditional")`. `if (\PHP_VERSION_ID >= 80000) { class TokenPolyfill
/// extends \PhpToken {} return; }` in PHP-Parser declares the class one way
/// and the file's top level another; which one PHP declares is decided when
/// it runs.
pub(crate) fn collect_conditional_classes(
    tree: &tree_sitter::Tree,
    source: &str,
) -> Vec<(u32, String, String)> {
    let mut found = Vec::new();
    super::walk_tree(tree.root_node(), &mut |node| {
        if !matches!(
            node.kind(),
            "class_declaration"
                | "interface_declaration"
                | "trait_declaration"
                | "enum_declaration"
        ) {
            return;
        }
        let parent = node.parent();
        let top = parent.is_some_and(|p| {
            p.kind() == "program"
                || (p.kind() == "compound_statement"
                    && p.parent()
                        .is_some_and(|n| n.kind() == "namespace_definition"))
        });
        if let (false, Some(name)) = (top, node.child_by_field_name("name")) {
            found.push((
                node.start_position().row as u32 + 1,
                node_text(name, source).to_string(),
                "conditional".to_string(),
            ));
        }
    });
    found
}

/// The classes and interfaces each anonymous class extends or implements,
/// whole: `new class extends Base { … }` overrides `Base`'s methods with
/// no class name an entity could carry.
pub(crate) fn collect_anonymous_bases(tree: &tree_sitter::Tree, source: &str) -> Vec<String> {
    let names = FileNames::of(tree, source);
    let mut found = Vec::new();
    super::walk_tree(tree.root_node(), &mut |node| {
        if node.kind() != "anonymous_class" {
            return;
        }
        let mut cursor = node.walk();
        for clause in node.children(&mut cursor) {
            if !matches!(clause.kind(), "base_clause" | "class_interface_clause") {
                continue;
            }
            let mut inner = clause.walk();
            found.extend(
                clause
                    .named_children(&mut inner)
                    .map(|named| names.whole(named, source)),
            );
        }
    });
    found
}

/// How many `namespace` declarations a file makes.
pub(crate) fn namespaces_declared(tree: &tree_sitter::Tree) -> usize {
    let mut cursor = tree.root_node().walk();
    let count = tree
        .root_node()
        .named_children(&mut cursor)
        .filter(|n| n.kind() == "namespace_definition")
        .count();
    count
}

/// The namespace a file declares, its `\` written `.`; the first one when a
/// file declares several.
pub(crate) fn file_namespace(tree: &tree_sitter::Tree, source: &str) -> Option<String> {
    let mut cursor = tree.root_node().walk();
    let declared = tree
        .root_node()
        .named_children(&mut cursor)
        .find(|n| n.kind() == "namespace_definition")?;
    let mut inner = declared.walk();
    let name = declared
        .named_children(&mut inner)
        .find(|c| c.kind() == "namespace_name")?;
    Some(node_text(name, source).replace('\\', "."))
}

#[cfg(test)]
mod tests;
