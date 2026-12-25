//! The types a library declares, read where the project installed it.
//!
//! A call on a value a library made — `session.info.get(…)` where `session`
//! is SQLAlchemy's `AsyncSession` — reaches nothing of the tree when the
//! library says what `info` is (`Dict[Any, Any]`), and may reach the tree's
//! own object when it says `Any`, as click's `ctx.obj` does. Without the
//! library's own declarations the two read the same, and the analysis keeps
//! both open.
//!
//! What is read is TYPES, never entities: a library adds no node to the
//! graph. Each class the tree imports from a library is read for the members
//! whose type it writes — annotated attributes and properties — and so is
//! each class those members name, a few steps deep; each function a module
//! the tree imports declares, for its return type. The rows join the tables
//! the tree's own declarations fill, under names the tree declares nothing
//! of, so every rule that walks a field or a return walks these too.
//!
//! Python from a stub (`.pyi`) where one is installed and from the annotated
//! source otherwise; the standard library from the typeshed stubs a type
//! checker installs beside it. The JavaScript platform — `Response`,
//! `Headers`, `AbortSignal` — from the `lib.*.d.ts` files TypeScript ships.
//! Opt-in, because it reads outside the analysed tree: what was read is
//! recorded, package by package, with its version.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

/// How many classes are read at most, all libraries together.
const CLASS_BUDGET: usize = 400;

/// How many module files are read at most, all libraries together.
const FILE_BUDGET: usize = 200;

/// Annotations that name no type a call could be judged against: the absence
/// of one, or a form over several.
const NO_TYPE: &[&str] = &[
    "Any",
    "object",
    "None",
    "Self",
    "TypeVar",
    "Callable",
    "Union",
    "Literal",
    "Type",
    "type",
    "TypeGuard",
    "TypeIs",
    "Never",
    "NoReturn",
    "Unpack",
    "ParamSpec",
];

/// Wrappers whose first argument is the type: `ClassVar[int]` is an `int`.
const TRANSPARENT: &[&str] = &[
    "ClassVar",
    "Final",
    "Annotated",
    "Required",
    "NotRequired",
    "ReadOnly",
];

/// Containers whose member type is a name the tree may also write, read as
/// the container: `Dict[str, int]` is a `dict`.
const CONTAINERS: &[(&str, &str)] = &[
    ("Dict", "dict"),
    ("dict", "dict"),
    ("Mapping", "Mapping"),
    ("MutableMapping", "MutableMapping"),
    ("MappingProxyType", "MappingProxyType"),
    ("List", "list"),
    ("list", "list"),
    ("Sequence", "Sequence"),
    ("Set", "set"),
    ("set", "set"),
    ("FrozenSet", "frozenset"),
    ("frozenset", "frozenset"),
    ("Tuple", "tuple"),
    ("tuple", "tuple"),
    ("OrderedDict", "OrderedDict"),
];

/// What the libraries say, ready for the resolver's tables.
#[derive(Debug, Default)]
pub(crate) struct LibraryTypes {
    /// `(type, member, its type)`: `("AsyncSession", "info", "dict")`, and an
    /// element under `member[]`: `("Table", "indexes[]", "Index")`.
    pub fields: Vec<(String, String, String)>,
    /// `(module::function, the type it returns)`: `("inspect::signature",
    /// "Signature")`.
    pub returns: Vec<(String, String)>,
    /// What was read: `python:sqlalchemy` → its version, `python:stdlib` →
    /// the typeshed copy's.
    pub read: BTreeMap<String, String>,
}

/// A class as read: its annotated members `(name, annotation)`, and its bases
/// as written.
type ClassRead = (Vec<(String, String)>, Vec<String>);

/// One module file, read for what it declares.
#[derive(Debug, Default)]
struct ModuleFile {
    /// Class name → its annotated members, and its bases as written.
    classes: HashMap<String, ClassRead>,
    /// Module-level function → the return annotation as written.
    functions: HashMap<String, String>,
    /// A name brought in: local name → (module, name there).
    imported: HashMap<String, (String, String)>,
    /// `X = Dict[Any, Any]`: a type alias, as written.
    aliases: HashMap<String, String>,
}

/// Where a Python environment keeps what it installed.
struct Environment {
    site_packages: PathBuf,
    typeshed: Option<PathBuf>,
}

/// Read what the libraries the tree imports declare, from the environment at
/// `python_env` (a virtualenv's root). `imported` is every module the tree's
/// Python files import, with the names taken from it (`*` for the module).
pub(crate) fn read_python(
    python_env: &Path,
    imported: &[(String, String)],
    is_the_trees: impl Fn(&str) -> bool,
) -> LibraryTypes {
    let Some(env) = environment(python_env) else {
        return LibraryTypes::default();
    };
    let mut reader = Reader {
        env,
        files: HashMap::new(),
        found: LibraryTypes::default(),
        classes_read: HashSet::new(),
    };
    let mut queue: VecDeque<(String, String, u8)> = VecDeque::new();
    for (module, name) in imported {
        if is_the_trees(module) {
            continue;
        }
        if name == "*" {
            reader.read_functions(module, &mut queue);
        } else {
            queue.push_back((module.clone(), name.clone(), 0));
        }
    }
    while let Some((module, name, depth)) = queue.pop_front() {
        if reader.classes_read.len() >= CLASS_BUDGET {
            break;
        }
        reader.read_class(&module, &name, depth, &mut queue);
    }
    reader.found
}

/// The `lib.*.d.ts` files of a TypeScript install that declare the platform:
/// the DOM, and the language's own objects.
const PLATFORM_LIBS: &[&str] = &[
    "lib.dom.d.ts",
    "lib.es5.d.ts",
    "lib.es2015.collection.d.ts",
    "lib.es2015.iterable.d.ts",
    "lib.es2015.promise.d.ts",
];

/// What the platform declares, from a TypeScript install's `lib` directory
/// (`node_modules/typescript/lib`): the fields of its interfaces,
/// `Response.headers` a `Headers`.
pub(crate) fn read_typescript_lib(lib: &Path) -> LibraryTypes {
    let mut found = LibraryTypes::default();
    let mut parser = tree_sitter::Parser::new();
    if parser
        .set_language(&tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into())
        .is_err()
    {
        return found;
    }
    for name in PLATFORM_LIBS {
        let Ok(source) = std::fs::read_to_string(lib.join(name)) else {
            continue;
        };
        if let Some(tree) = parser.parse(&source, None) {
            found
                .fields
                .extend(crate::parser::typescript::collect_fields(&tree, &source));
        }
    }
    if !found.fields.is_empty() {
        let version = std::fs::read_to_string(lib.join("../package.json"))
            .ok()
            .and_then(|json| serde_json::from_str::<serde_json::Value>(&json).ok())
            .and_then(|v| v.get("version")?.as_str().map(str::to_string));
        found.read.insert(
            "typescript:lib".to_string(),
            version.unwrap_or_else(|| "unknown".to_string()),
        );
    }
    found
}

/// What was read, kept apart by the language it answers for: a Python
/// library's `Response` and the platform's `Response` are two types that
/// share a name, and a call written in Python is judged by the first only.
#[derive(Debug, Default)]
pub(crate) struct Libraries {
    /// What Python libraries declare, for calls written in Python.
    pub python: LibraryTypes,
    /// What the JavaScript platform declares, for the JavaScript family.
    pub platform: LibraryTypes,
}

impl Libraries {
    /// Everything read, both languages, package by package.
    pub(crate) fn read(&self) -> BTreeMap<String, String> {
        let mut read = self.python.read.clone();
        read.extend(self.platform.read.clone());
        read
    }
}

/// The site-packages and typeshed directories of a virtualenv.
fn environment(root: &Path) -> Option<Environment> {
    let lib = root.join("lib");
    let site_packages = std::fs::read_dir(&lib)
        .ok()?
        .filter_map(|d| d.ok())
        .map(|d| d.path().join("site-packages"))
        .find(|p| p.is_dir())?;
    let typeshed = Some(site_packages.join("mypy/typeshed/stdlib")).filter(|p| p.is_dir());
    Some(Environment {
        site_packages,
        typeshed,
    })
}

/// The walk over libraries: files read once, classes read once.
struct Reader {
    env: Environment,
    files: HashMap<String, Option<ModuleFile>>,
    found: LibraryTypes,
    classes_read: HashSet<(String, String)>,
}

impl Reader {
    /// Every function a module declares, for its return type; and the class
    /// each returns, queued.
    fn read_functions(&mut self, module: &str, queue: &mut VecDeque<(String, String, u8)>) {
        let Some(file) = self.module(module) else {
            return;
        };
        let returns: Vec<(String, String)> = file
            .functions
            .iter()
            .filter_map(|(f, written)| Some((f.clone(), a_type(written, &file.aliases)?)))
            .collect();
        for (function, named) in returns {
            queue.push_back((module.to_string(), named.clone(), 1));
            self.found
                .returns
                .push((format!("{}::{function}", module.replace('.', "::")), named));
        }
    }

    /// One class: its members' types recorded, the classes they name and its
    /// bases queued, following a name the module only imports to the module
    /// that declares it.
    fn read_class(
        &mut self,
        module: &str,
        name: &str,
        depth: u8,
        queue: &mut VecDeque<(String, String, u8)>,
    ) {
        let Some((module, name)) = self.declaring(module, name, 0) else {
            return;
        };
        if !self.classes_read.insert((module.clone(), name.clone())) {
            return;
        }
        let Some(file) = self.module(&module) else {
            return;
        };
        let Some((members, bases)) = file.classes.get(&name).cloned() else {
            return;
        };
        let aliases = file.aliases.clone();
        let aliases = &aliases;
        let mut named = Vec::new();
        let members: Vec<(String, String)> = members
            .into_iter()
            .map(|(member, written)| {
                let written = self.through_aliases(&module, &written, 0);
                (member, written)
            })
            .collect();
        for (member, written) in &members {
            if let Some(element) = an_element(written, aliases) {
                self.found
                    .fields
                    .push((name.clone(), format!("{member}[]"), element.clone()));
                named.push(element);
            }
            if let Some(t) = a_type(written, aliases) {
                self.found
                    .fields
                    .push((name.clone(), member.clone(), t.clone()));
                named.push(t);
            }
        }
        if depth < 4 {
            for t in named.into_iter().chain(bases.iter().cloned()) {
                queue.push_back((module.clone(), t, depth + 1));
            }
        }
        self.inherit(&name, &bases);
    }

    /// An annotation with an alias the module imports replaced by what the
    /// alias stands for: `_InfoType`, imported from `sql._typing` where it is
    /// `Dict[Any, Any]`.
    fn through_aliases(&mut self, module: &str, written: &str, hops: u8) -> String {
        let bare = without_optional(unquoted(written));
        if hops > 3 || !bare.chars().all(|c| c.is_alphanumeric() || c == '_') {
            return written.to_string();
        }
        let Some(file) = self.module(module) else {
            return written.to_string();
        };
        if let Some(alias) = file.aliases.get(bare) {
            return alias.clone();
        }
        let Some((from, original)) = file.imported.get(bare).cloned() else {
            return written.to_string();
        };
        let from = absolute(module, &from, self.is_a_package(module));
        self.through_aliases(&from, &original, hops + 1)
    }

    /// A subclass answers for the members its bases declare, where it does
    /// not declare them itself.
    fn inherit(&mut self, name: &str, bases: &[String]) {
        let own: HashSet<String> = self
            .found
            .fields
            .iter()
            .filter(|(t, _, _)| t == name)
            .map(|(_, m, _)| m.clone())
            .collect();
        let inherited: Vec<(String, String, String)> = self
            .found
            .fields
            .iter()
            .filter(|(t, m, _)| bases.contains(t) && !own.contains(m))
            .map(|(_, m, ty)| (name.to_string(), m.clone(), ty.clone()))
            .collect();
        self.found.fields.extend(inherited);
    }

    /// The module that declares `name`, following imports from one module to
    /// the next — a package's `__init__` re-exports most of what it offers.
    fn declaring(&mut self, module: &str, name: &str, hops: u8) -> Option<(String, String)> {
        let file = self.module(module)?;
        if file.classes.contains_key(name) {
            return Some((module.to_string(), name.to_string()));
        }
        let (from, original) = file.imported.get(name)?.clone();
        let from = absolute(module, &from, self.is_a_package(module));
        (hops < 6)
            .then(|| self.declaring(&from, &original, hops + 1))
            .flatten()
    }

    /// Whether a module is a package, whose relative imports start inside it.
    fn is_a_package(&self, module: &str) -> bool {
        self.path_of(module)
            .is_some_and(|p| p.file_stem().is_some_and(|s| s == "__init__"))
    }

    /// A module, read once.
    fn module(&mut self, module: &str) -> Option<&ModuleFile> {
        if !self.files.contains_key(module) {
            let read = (self.files.len() < FILE_BUDGET)
                .then(|| self.path_of(module))
                .flatten()
                .and_then(|path| {
                    self.note_version(module, &path);
                    std::fs::read_to_string(path).ok()
                })
                .map(|source| read_module(&source));
            self.files.insert(module.to_string(), read);
        }
        self.files.get(module)?.as_ref()
    }

    /// The file a dotted module name is: a stub first, then the source; the
    /// standard library from typeshed.
    fn path_of(&self, module: &str) -> Option<PathBuf> {
        let parts: Vec<&str> = module.split('.').collect();
        let top = *parts.first()?;
        let rel: PathBuf = parts.iter().collect();
        let in_the_stdlib = self
            .env
            .typeshed
            .as_ref()
            .filter(|t| t.join(format!("{top}.pyi")).is_file() || t.join(top).is_dir());
        let bases: Vec<(PathBuf, &[&str])> = match in_the_stdlib {
            Some(typeshed) => vec![(typeshed.join(&rel), &["pyi"])],
            None => {
                let stubs: PathBuf = std::iter::once(format!("{top}-stubs"))
                    .chain(parts[1..].iter().map(|p| p.to_string()))
                    .collect();
                vec![
                    (self.env.site_packages.join(stubs), &["pyi"]),
                    (self.env.site_packages.join(&rel), &["pyi", "py"]),
                ]
            }
        };
        bases.into_iter().find_map(|(base, extensions)| {
            extensions.iter().find_map(|ext| {
                let single = PathBuf::from(format!("{}.{ext}", base.display()));
                let package = base.join(format!("__init__.{ext}"));
                [single, package].into_iter().find(|p| p.is_file())
            })
        })
    }

    /// The version of the distribution a module file belongs to, recorded
    /// once per top-level package.
    fn note_version(&mut self, module: &str, path: &Path) {
        let top = module.split('.').next().unwrap_or(module);
        let key = if self
            .env
            .typeshed
            .as_ref()
            .is_some_and(|t| path.starts_with(t))
        {
            "python:stdlib".to_string()
        } else {
            format!("python:{top}")
        };
        if self.found.read.contains_key(&key) {
            return;
        }
        let version = if key == "python:stdlib" {
            self.version_of("mypy")
        } else {
            self.version_of(top)
        };
        self.found
            .read
            .insert(key, version.unwrap_or_else(|| "unknown".to_string()));
    }

    /// The `Version:` of the `*.dist-info` a distribution installed.
    fn version_of(&self, distribution: &str) -> Option<String> {
        let wanted = distribution.to_lowercase().replace('-', "_");
        std::fs::read_dir(&self.env.site_packages)
            .ok()?
            .filter_map(|d| d.ok())
            .map(|d| d.path())
            .filter(|p| {
                p.file_name().is_some_and(|n| {
                    let n = n.to_string_lossy().to_lowercase();
                    n.ends_with(".dist-info") && n.starts_with(&format!("{wanted}-"))
                })
            })
            .find_map(|p| {
                std::fs::read_to_string(p.join("METADATA"))
                    .ok()?
                    .lines()
                    .find_map(|l| l.strip_prefix("Version: ").map(str::to_string))
            })
    }
}

/// `from .session import X` inside `pkg.ext.asyncio` (a package): the module
/// it names, absolute.
fn absolute(module: &str, from: &str, is_a_package: bool) -> String {
    let dots = from.chars().take_while(|c| *c == '.').count();
    if dots == 0 {
        return from.to_string();
    }
    let mut base: Vec<&str> = module.split('.').collect();
    let up = if is_a_package { dots - 1 } else { dots };
    base.truncate(base.len().saturating_sub(up));
    let rest = &from[dots..];
    if rest.is_empty() {
        base.join(".")
    } else {
        base.push(rest);
        base.join(".")
    }
}

/// The type an annotation names, as a bare name a member can be looked up
/// on: `Optional[Session]` and `"Session"` are `Session`, `Dict[Any, Any]`
/// is `dict`; `Any`, a type variable, a union of two types name none.
fn a_type(written: &str, aliases: &HashMap<String, String>) -> Option<String> {
    let written = unquoted(written);
    let written = aliases.get(written).map(String::as_str).unwrap_or(written);
    let written = without_optional(unquoted(written));
    let (base, args) = written.split_once('[').unwrap_or((written, ""));
    let base = base.trim().rsplit('.').next()?;
    if TRANSPARENT.contains(&base) {
        let first = args.strip_suffix(']')?.split(',').next()?;
        return a_type(first, aliases);
    }
    if let Some((_, container)) = CONTAINERS.iter().find(|(c, _)| *c == base) {
        return Some(container.to_string());
    }
    let named = base.chars().next().is_some_and(char::is_alphabetic)
        && base.chars().all(|c| c.is_alphanumeric() || c == '_')
        && !written.contains('|')
        && !NO_TYPE.contains(&base)
        && base.chars().any(char::is_lowercase)
        && base.len() > 2;
    named.then(|| base.to_string())
}

/// The element of a collection annotation: `Set[Index]` is `Index`.
fn an_element(written: &str, aliases: &HashMap<String, String>) -> Option<String> {
    let written = without_optional(unquoted(written));
    let (base, args) = written.split_once('[')?;
    let base = base.trim().rsplit('.').next()?;
    let one = matches!(
        base,
        "Set"
            | "set"
            | "List"
            | "list"
            | "Sequence"
            | "FrozenSet"
            | "frozenset"
            | "Iterable"
            | "Collection"
    );
    let inner = args.strip_suffix(']')?;
    (one && !inner.contains(','))
        .then(|| a_type(inner, aliases))
        .flatten()
}

/// `Optional[T]` and `T | None` as `T`.
fn without_optional(written: &str) -> &str {
    let written = written.trim();
    if let Some(inner) = written
        .strip_prefix("Optional[")
        .and_then(|w| w.strip_suffix(']'))
    {
        return inner.trim();
    }
    written
        .strip_suffix("| None")
        .or_else(|| written.strip_prefix("None |"))
        .map(str::trim)
        .unwrap_or(written)
}

/// An annotation written as a string: `"Session"`.
fn unquoted(written: &str) -> &str {
    written.trim().trim_matches(['"', '\''])
}

/// What one module file declares.
fn read_module(source: &str) -> ModuleFile {
    let mut parser = tree_sitter::Parser::new();
    let mut file = ModuleFile::default();
    if parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .is_err()
    {
        return file;
    }
    let Some(tree) = parser.parse(source, None) else {
        return file;
    };
    read_block(tree.root_node(), source, &mut file);
    file
}

/// The statements of a module, or of a block of it: a stub declares most of
/// the standard library under `if sys.version_info >= …:`, and each branch is
/// read — the later one wins where two declare one name.
fn read_block(block: tree_sitter::Node, source: &str, file: &mut ModuleFile) {
    let mut cursor = block.walk();
    for statement in block.named_children(&mut cursor) {
        match statement.kind() {
            "if_statement" | "elif_clause" | "else_clause" => {
                let mut inner = statement.walk();
                for part in statement.named_children(&mut inner) {
                    if matches!(part.kind(), "block" | "elif_clause" | "else_clause") {
                        read_block(part, source, file);
                    }
                }
            }
            _ => read_statement(statement, source, file),
        }
    }
}

/// One top-level statement: a class, a function, an import or an alias.
fn read_statement(statement: tree_sitter::Node, source: &str, file: &mut ModuleFile) {
    let text = |n: tree_sitter::Node| source[n.byte_range()].to_string();
    let definition = if statement.kind() == "decorated_definition" {
        statement.child_by_field_name("definition")
    } else {
        Some(statement)
    };
    let Some(node) = definition else {
        return;
    };
    match node.kind() {
        "class_definition" => {
            if let Some(name) = node.child_by_field_name("name") {
                file.classes
                    .insert(text(name), read_class_body(node, source));
            }
        }
        "function_definition" => {
            if let (Some(name), Some(returns)) = (
                node.child_by_field_name("name"),
                node.child_by_field_name("return_type"),
            ) {
                file.functions.insert(text(name), text(returns));
            }
        }
        "import_from_statement" => read_import(node, source, file),
        "expression_statement" => read_alias(node, source, file),
        _ => {}
    }
}

/// `from m import a, b as c`: each local name and where it comes from.
fn read_import(node: tree_sitter::Node, source: &str, file: &mut ModuleFile) {
    let text = |n: tree_sitter::Node| source[n.byte_range()].to_string();
    let Some(module) = node.child_by_field_name("module_name") else {
        return;
    };
    let module = text(module);
    let mut cursor = node.walk();
    for part in node.children_by_field_name("name", &mut cursor) {
        let (local, original) = match part.kind() {
            "aliased_import" => match (
                part.child_by_field_name("alias"),
                part.child_by_field_name("name"),
            ) {
                (Some(alias), Some(name)) => (text(alias), text(name)),
                _ => continue,
            },
            _ => (text(part), text(part)),
        };
        file.imported.insert(local, (module.clone(), original));
    }
}

/// `_InfoType = Dict[Any, Any]` at the top of a module: a type alias.
fn read_alias(node: tree_sitter::Node, source: &str, file: &mut ModuleFile) {
    let Some(assignment) = node.named_child(0).filter(|a| a.kind() == "assignment") else {
        return;
    };
    let (Some(left), Some(right)) = (
        assignment.child_by_field_name("left"),
        assignment.child_by_field_name("right"),
    ) else {
        return;
    };
    if left.kind() == "identifier"
        && matches!(right.kind(), "subscript" | "identifier" | "attribute")
    {
        file.aliases.insert(
            source[left.byte_range()].to_string(),
            source[right.byte_range()].to_string(),
        );
    }
}

/// A class body's annotated members — `x: T`, `@property def x(self) -> T` —
/// and its bases as written.
fn read_class_body(class: tree_sitter::Node, source: &str) -> ClassRead {
    let text = |n: tree_sitter::Node| source[n.byte_range()].to_string();
    let bases = class
        .child_by_field_name("superclasses")
        .map(|list| {
            let mut cursor = list.walk();
            list.named_children(&mut cursor)
                .filter(|b| matches!(b.kind(), "identifier" | "attribute" | "subscript"))
                .map(|b| {
                    let written = text(b);
                    let bare = written.split('[').next().unwrap_or(&written);
                    bare.rsplit('.').next().unwrap_or(bare).to_string()
                })
                .collect()
        })
        .unwrap_or_default();
    let mut members = Vec::new();
    if let Some(body) = class.child_by_field_name("body") {
        let mut cursor = body.walk();
        for statement in body.named_children(&mut cursor) {
            members.extend(a_member(statement, source));
        }
    }
    (members, bases)
}

/// One annotated member of a class body, as `(name, annotation)`.
fn a_member(statement: tree_sitter::Node, source: &str) -> Option<(String, String)> {
    let text = |n: tree_sitter::Node| source[n.byte_range()].to_string();
    if statement.kind() == "expression_statement" {
        let assignment = statement
            .named_child(0)
            .filter(|a| a.kind() == "assignment")?;
        let left = assignment
            .child_by_field_name("left")
            .filter(|l| l.kind() == "identifier")?;
        let written = assignment.child_by_field_name("type")?;
        return Some((text(left), text(written)));
    }
    if statement.kind() != "decorated_definition" {
        return None;
    }
    let mut cursor = statement.walk();
    let a_property = statement.named_children(&mut cursor).any(|d| {
        d.kind() == "decorator" && text(d).trim_start_matches('@').trim().ends_with("property")
    });
    let function = statement
        .child_by_field_name("definition")
        .filter(|f| a_property && f.kind() == "function_definition")?;
    Some((
        text(function.child_by_field_name("name")?),
        text(function.child_by_field_name("return_type")?),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_annotation_names_the_type_a_member_is_looked_up_on() {
        let aliases: HashMap<String, String> =
            [("_InfoType".to_string(), "Dict[Any, Any]".to_string())].into();
        assert_eq!(
            a_type("Optional[Session]", &aliases).as_deref(),
            Some("Session")
        );
        assert_eq!(a_type("\"Session\"", &aliases).as_deref(), Some("Session"));
        assert_eq!(a_type("_InfoType", &aliases).as_deref(), Some("dict"));
        assert_eq!(a_type("Any", &aliases), None);
        assert_eq!(a_type("_T", &aliases), None);
        assert_eq!(a_type("A | B", &aliases), None);
        assert_eq!(an_element("Set[Index]", &aliases).as_deref(), Some("Index"));
    }

    #[test]
    fn a_relative_import_is_made_absolute() {
        assert_eq!(
            absolute("sqlalchemy.ext.asyncio", ".session", true),
            "sqlalchemy.ext.asyncio.session"
        );
        assert_eq!(
            absolute("sqlalchemy.orm.session", ".base", false),
            "sqlalchemy.orm.base"
        );
        assert_eq!(absolute("a.b", "..c", true), "a.c");
    }

    #[test]
    fn a_module_is_read_for_classes_functions_imports_and_aliases() {
        let file = read_module(
            "from .base import Index as Index\n\
             _InfoType = Dict[Any, Any]\n\
             def signature(obj) -> Signature: ...\n\
             class Table(Base):\n\
             \x20   indexes: Set[Index]\n\
             \x20   @property\n\
             \x20   def info(self) -> _InfoType: ...\n",
        );
        assert_eq!(
            file.functions.get("signature").map(String::as_str),
            Some("Signature")
        );
        assert!(file.imported.contains_key("Index"));
        assert!(file.aliases.contains_key("_InfoType"));
        let (members, bases) = &file.classes["Table"];
        assert_eq!(bases, &vec!["Base".to_string()]);
        assert_eq!(members.len(), 2);
    }
}
