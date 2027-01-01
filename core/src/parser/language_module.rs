//! Languages defined in another crate.
//!
//! The engine reads fourteen languages of its own. A binary built on this crate
//! can add more: it implements [`LanguageModule`] for each one and calls
//! [`register`] once, before the first analysis. A registered language is then
//! read like a built-in one — discovered by its extensions, parsed by its
//! grammar, reported under its name — and everything the module does not
//! provide falls to rules the engine already has, which leave a call
//! unresolved rather than invent an edge.
//!
//! Registration happens at compile time, in the binary that links the module.
//! There is no loading of a shared library at run time: that would need a
//! stable extractor ABI, which Rust does not give.
//!
//! Published as `muundo_core::languages`.

use super::position_map::Rewrite;
use crate::models::{CallEdge, Dependency, Entity, EntityKind, UseDefChain, Visibility};
use std::collections::HashMap;
use std::sync::OnceLock;

pub use super::position_map::PositionMap;

/// The tree-sitter crate this engine parses with. A module's grammar is built
/// against this version, and its trees are handed to the module as this
/// crate's types.
pub use tree_sitter;

/// Case policy for imports naming declared modules rather than file stems.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ModuleNameCase {
    /// A declaration matches the exact spelling of the import.
    Exact,
    /// ASCII letter case does not distinguish module names.
    AsciiInsensitive,
}

/// Split an explicitly qualified module/type name, not a path or bare name.
/// Both module and type must be written, with the last `.` or `::` separating
/// them. No path, generic syntax or whitespace is inferred.
pub(crate) fn qualified_type_parts(target: &str) -> Option<(&str, &str)> {
    if target.contains(['/', '\\', '<', '>', '(', ')']) || target.chars().any(char::is_whitespace) {
        return None;
    }
    let (at, width) = match (target.rfind('.'), target.rfind("::")) {
        (Some(dot), Some(colon)) if dot > colon => (dot, 1),
        (_, Some(colon)) => (colon, 2),
        (Some(dot), None) => (dot, 1),
        (None, None) => return None,
    };
    let (module, name) = (&target[..at], &target[at + width..]);
    (!module.is_empty() && !name.is_empty() && !name.contains(['.', ':'])).then_some((module, name))
}

/// Canonical key for an authored module/type pair under its opt-in policy.
pub(crate) fn qualified_type_key(target: &str, case: ModuleNameCase) -> Option<String> {
    let (module, name) = qualified_type_parts(target)?;
    Some(match case {
        ModuleNameCase::Exact => format!("{module}\0{name}"),
        ModuleNameCase::AsciiInsensitive => format!(
            "{}\0{}",
            module.to_ascii_lowercase(),
            name.to_ascii_lowercase()
        ),
    })
}

/// Compare authored module or type names according to their registered
/// language's case policy; only ASCII letters fold in insensitive mode.
pub(crate) fn module_name_matches(a: &str, b: &str, case: ModuleNameCase) -> bool {
    match case {
        ModuleNameCase::Exact => a == b,
        ModuleNameCase::AsciiInsensitive => a.eq_ignore_ascii_case(b),
    }
}

/// One language, read by the engine from another crate.
///
/// A module states what its language is and what one file of it holds.
/// The optional preparation hooks default to reading the file as written,
/// and import resolution defaults to the engine's case-sensitive generic
/// rules.
pub trait LanguageModule: Send + Sync + 'static {
    /// The name the language is reported and selected under (`"fortran"`):
    /// lowercase ASCII letters, digits and `_`, starting with a letter.
    fn name(&self) -> &'static str;

    /// The file extensions that select it, without the dot. They are compared
    /// case for case, so `F90` is listed beside `f90` when both are written.
    fn extensions(&self) -> &'static [&'static str];

    /// The grammar that parses it.
    fn grammar(&self) -> tree_sitter::Language;

    /// This module's build identity, recorded in every report made with it.
    ///
    /// The package version alone is not enough: the parse cache keeps what a
    /// module extracted, keyed by this value, so an extractor changed without
    /// a new version would be served its old answers. Combine the version with
    /// a fingerprint of the module's own sources, made by its build script.
    fn version(&self) -> &'static str;

    /// The version of the grammar crate, patch level included, as a report's
    /// `grammar_versions` names it.
    fn grammar_version(&self) -> &'static str;

    /// Read one parsed file into `out`.
    ///
    /// Entities need `file_path`, `line_number`, `end_line` and a
    /// `qualified_name` of the form `<file>::<scope>::<name>`; a call edge's
    /// caller is such a name. A call whose written declarations remain
    /// ambiguous may explicitly use Undetermined with SeveralCandidates,
    /// its raw callee repeated in wrote, and no placement, declaration line
    /// or resolver claim. It remains open rather than being promoted by a
    /// generic name guess. `documented` is the module's to set, because the
    /// engine does not know the language's comment syntax: left `None`, the
    /// entity counts as not assessed.
    fn extract(&self, input: &ExtractInput<'_>, out: &mut FileFacts);

    /// Whether import targets name file stems (or their path-segment suffixes)
    /// in this language, ignoring ASCII letter case, as COBOL COPY does.
    ///
    /// The engine resolves a target only if exactly one file of this
    /// registered language matches all of the target's trailing path
    /// segments. It never rewrites the declared target. An absent or
    /// ambiguous match is unresolved, not evidence of an outside dependency.
    ///
    /// This is opt-in: existing modules retain the generic case-sensitive
    /// resolver and its classification.
    fn case_insensitive_file_stem_imports(&self) -> bool {
        false
    }

    /// Opt in when imports name declarations (`FileFacts::export` of a
    /// same-file `EntityKind::Module`) instead of paths. A unique file of this
    /// registered language exporting that name is the only possible match.
    /// Missing and ambiguous module names are not guessed from a file stem.
    /// Only an unambiguous explicit file operand may fall back to an exact
    /// source-relative path of the same language. The selected case policy
    /// supersedes the file-stem rule.
    fn declared_module_imports(&self) -> Option<ModuleNameCase> {
        None
    }

    /// Also resolve qualified `Extends` targets in reports via explicit type
    /// exports (`FileFacts::export("Module.Type", actual_type_qualified_name)`).
    /// Requires declared-module imports to be enabled. Only a unique actual
    /// Class/Struct/Interface in the unique exported module's file can answer.
    /// Bare targets and existing adapter classifications are left unchanged;
    /// an unmatched qualified reference is unresolved, never guessed.
    fn qualified_type_references(&self) -> bool {
        false
    }

    /// Also permit bare `Extends` names whose source file imports only
    /// uniquely declared local modules, exactly one of which exports the
    /// type. Requires qualified type references. Local type shadowing,
    /// unresolved/external imports and ambiguous or unproved imported type
    /// declarations keep the reference unresolved. No global name search.
    fn imported_type_references(&self) -> bool {
        false
    }

    /// Is this authored import known to name something outside the analysed
    /// tree (e.g. a standard library unit)? Only the module can know its own
    /// language's external names; the engine never delegates an in-tree path
    /// to the module. This deterministic, source-independent decision is part
    /// of the module's versioned semantics. For declared-module imports,
    /// actual local declarations (including ambiguity) and exact explicit
    /// file operands take precedence. Only an absent local name can be
    /// external. For the other import policies the hook supersedes matching.
    fn is_known_external_import(&self, _target: &str) -> bool {
        false
    }

    /// Optional, position-preserving handling of invalid UTF-8 bytes before
    /// any text-based preparation. Called only for a registered external
    /// module and only when the raw file is not valid UTF-8.
    ///
    /// The module may return a copy with invalid bytes replaced by ASCII
    /// spaces, solely where it can prove they are non-semantic (for example
    /// fixed-form comment text). Every valid UTF-8 byte and total length must
    /// stay identical, including CR/LF. The engine validates this contract and
    /// refuses any other replacement, as well as an undecodable result.
    ///
    /// The default refuses invalid UTF-8. Built-in language behaviour stays
    /// strict; this is not a lossy decoder. The file's raw digest remains the
    /// identity in reports/verification, and the cache includes the normalized
    /// text's digest. Extractors see the positional UTF-8 representation: raw
    /// non-UTF8 comment bytes cannot be returned as a Rust string.
    fn normalize_invalid_utf8(&self, source: &[u8], file_path: &str) -> Option<Vec<u8>> {
        let _ = (source, file_path);
        None
    }

    /// Rewrite one file's text before the grammar parses it, keeping every
    /// position; `None`, the default, parses the file as it is written.
    ///
    /// For what a grammar cannot read as written and a rewrite in place can:
    /// a fixed-form Fortran file whose column-1 `C` becomes `!` and whose
    /// columns past 72 become blanks, a Delphi `{$IFDEF}` branch the define
    /// set leaves out, blanked.
    ///
    /// The rewrite must have exactly the file's length in bytes and keep every
    /// line break where it is — each `\n` and `\r` at its offset, and no
    /// other byte made one — so a line, a column and a byte offset of the
    /// rewritten text are the same in the file. A rewrite that does not is
    /// refused: the file is skipped as `parse_error`, with a sentence naming
    /// the module and what moved.
    ///
    /// The grammar parses the rewritten text, and [`ExtractInput::source`] is
    /// it; [`ExtractInput::original`] is the file as written. The file keeps
    /// its own text: its digest, `file_hashes`, the snapshot id and `verify`
    /// are the file's. The parse cache files the facts under the rewritten
    /// text as well, so a rewrite that depends on more than the bytes — a
    /// define set — is never answered with another rewrite's facts. A file
    /// read through a rewrite is as complete as one read as written: nothing
    /// in the report marks it.
    ///
    /// A rewrite that must change the length or the lines — a fixed-form
    /// file read as free form, a fragment wrapped in its unit — is made by
    /// [`LanguageModule::prepare_mapped`] instead, with a map of where its
    /// bytes came from.
    fn prepare(&self, source: &str, file_path: &str) -> Option<String> {
        let _ = (source, file_path);
        None
    }

    /// Rewrite one file's text before the grammar parses it, with any
    /// length, and say where each byte of the rewrite came from; `None`
    /// parses the file as written.
    ///
    /// The default is [`LanguageModule::prepare`]'s rewrite, made in place:
    /// a module that overrides this one is not asked for `prepare`.
    ///
    /// Made with [`Prepared::in_place`], the rewrite is held to `prepare`'s
    /// rule. Made with [`Prepared::mapped`], it may add, remove and move
    /// bytes and line breaks — Fortran read as free form, where a joined
    /// continuation adds ` &` to the line before it and what is past column
    /// 72 is dropped; a fragment read as `module m__frag\n` + the file +
    /// `\nend module\n` — and its [`PositionMap`] brings every position back
    /// to the file. A map that does not start at byte 0, that goes back in
    /// the rewrite or in the file, that reaches past the end of either, or
    /// that splits a character is refused: the file is skipped as
    /// `parse_error`, with a sentence naming the module and what is wrong.
    ///
    /// Under a map, [`ExtractInput::source`] is the rewrite and every
    /// position the module reports is one of it, as the tree gives it —
    /// lines and columns of entities, call edges and links, dependencies,
    /// chains and body features. Once the module has extracted, the engine
    /// brings each one back to the file's line and column; a byte the
    /// rewrite changed in place stands for the byte it replaced. A fact that
    /// STARTS in text the rewrite added (an inserted stretch, as the
    /// wrapper's `module m__frag`) has no place in the file and is dropped,
    /// with the complexity and the exports that name a dropped entity; one
    /// that ENDS there ends at the last line of the file before it. A call
    /// of the file that a dropped entity made — the file's text indented
    /// into the wrapper's body — is given to the innermost entity of the
    /// file enclosing it, else to `<file>::<module>`. Qualified names are
    /// the module's: one it builds under the wrapper's scope
    /// (`m__frag::f`) names a scope the file does not hold, so the module
    /// leaves the wrapper out of them.
    ///
    /// A call, which has a column, lands exactly. An entity built with
    /// [`entity`] is placed by its node's bytes, and dropped when its first
    /// byte is the rewrite's own. A position the module computes alone —
    /// a line with no column, an entity built by hand — is read where its
    /// line of the rewrite starts: on a line joined from several of the
    /// file's, it is placed on the first of them.
    /// [`entity`] reads its snippet and digest from the file through the map
    /// — what the file wrote from the entity's first byte to its last,
    /// anything the rewrite removed between them included — whichever text
    /// it is handed. A file read through a map keeps no syntax tree after it
    /// is read: the tree's ranges are not the file's.
    ///
    /// The parse cache files the facts under the file's bytes, the module's
    /// identity, the rewrite and its map.
    fn prepare_mapped(&self, source: &str, file_path: &str) -> Option<Prepared> {
        self.prepare(source, file_path).map(Prepared::in_place)
    }
}

/// A file's text as [`LanguageModule::prepare_mapped`] rewrote it: in place,
/// or with a map of where its bytes came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {
    /// The text the grammar reads.
    text: String,
    /// Where its bytes came from; `None` for a rewrite in place.
    map: Option<PositionMap>,
}

impl Prepared {
    /// A rewrite in place, held to [`LanguageModule::prepare`]'s rule: the
    /// file's length, and every line break where it was.
    pub fn in_place(text: String) -> Self {
        Self { text, map: None }
    }

    /// A rewrite of any length, whose positions `map` brings back to the
    /// file.
    pub fn mapped(text: String, map: PositionMap) -> Self {
        Self {
            text,
            map: Some(map),
        }
    }
}

/// One parsed file, and which optional facts the analysis asks for.
#[non_exhaustive]
pub struct ExtractInput<'a> {
    /// The file's syntax tree.
    pub tree: &'a tree_sitter::Tree,
    /// The text the grammar parsed, valid UTF-8: the file's own, or what
    /// [`LanguageModule::prepare`] or [`LanguageModule::prepare_mapped`]
    /// rewrote it to. Every node's range is a range of it.
    pub source: &'a str,
    /// The file as it is written. The same as `source` unless the module
    /// rewrote it. Rewritten in place, it has the same length and lines, so
    /// a node's range is a range of it too: hand it to [`entity`] for a
    /// snippet and a digest of what the file says. Rewritten under a map, a
    /// node's range is not one of it; [`entity`] then reads the file
    /// through the map, whichever text it is handed.
    pub original: &'a str,
    /// The file's path relative to the analysed root, `/`-separated.
    pub file_path: &'a str,
    /// Whether call edges are wanted.
    pub calls: bool,
    /// Whether module-scope use-def chains are wanted.
    pub module_chains: bool,
    /// Whether per-function cyclomatic complexity is wanted.
    pub cyclomatic: bool,
}

impl<'a> ExtractInput<'a> {
    /// An input asking for every fact, so a module can test its extractor on
    /// its own. `original` is `source`: the file read as written.
    pub fn new(tree: &'a tree_sitter::Tree, source: &'a str, file_path: &'a str) -> Self {
        Self {
            tree,
            source,
            original: source,
            file_path,
            calls: true,
            module_chains: true,
            cyclomatic: true,
        }
    }
}

/// What a module found in one file.
#[derive(Default)]
#[non_exhaustive]
pub struct FileFacts {
    /// Declarations.
    pub entities: Vec<Entity>,
    /// Imports and other references to another unit.
    pub dependencies: Vec<Dependency>,
    /// Calls, with the callee as written; the engine resolves them.
    pub call_edges: Vec<CallEdge>,
    /// Module-scope use-def chains, one per top-level variable.
    pub module_chains: Vec<UseDefChain>,
    /// Cyclomatic complexity per entity, keyed by its `qualified_name`.
    /// `muundo_core::metrics::cyclomatic::count_decisions` counts one.
    pub cyclomatic: HashMap<String, u32>,
    /// The symbols this file offers the rest of the tree — see
    /// [`FileFacts::export`].
    pub(crate) exports: Vec<Export>,
    /// The calls that name a symbol — see [`FileFacts::link_call`].
    pub(crate) links: Vec<Link>,
    /// The types this file declares, with their parents — see
    /// [`FileFacts::export_type`].
    pub(crate) types: Vec<TypeExport>,
    /// The members this file offers on a type — see
    /// [`FileFacts::export_member`].
    pub(crate) members: Vec<MemberExport>,
}

impl FileFacts {
    /// Offer `entity` (a `qualified_name` of this file) to the rest of the
    /// tree under `symbol`, as a linker would: a COBOL program under its
    /// `PROGRAM-ID`, a Fortran module procedure under `module::procedure`.
    pub fn export(&mut self, symbol: impl Into<String>, entity: impl Into<String>) {
        self.exports.push(Export {
            symbol: symbol.into(),
            entity: entity.into(),
        });
    }

    /// Record `edge`, a call that reaches whatever the tree exports under
    /// `symbol`.
    ///
    /// The engine resolves it as a linker would, across every file of the
    /// language: one export of that symbol places the call there, none sends
    /// it outside the tree, two or more leave it undetermined. Nothing else
    /// decides a linked call, the file's name included.
    pub fn link_call(&mut self, edge: CallEdge, symbol: impl Into<String>) {
        self.links.push(Link {
            line_number: edge.line_number,
            column: edge.column,
            symbol: symbol.into(),
            member: None,
        });
        self.call_edges.push(edge);
    }

    /// Declare the type the tree knows as `symbol`, and the types it is
    /// written to extend, in the order the source writes them.
    ///
    /// A type declared in several files has the parents of all of them. A
    /// parent no file declares is a type outside the tree.
    pub fn export_type<P: Into<String>>(
        &mut self,
        symbol: impl Into<String>,
        parents: impl IntoIterator<Item = P>,
    ) {
        self.types.push(TypeExport {
            symbol: symbol.into(),
            parents: parents.into_iter().map(Into::into).collect(),
        });
    }

    /// Offer `entity` (a `qualified_name` of this file) as the member
    /// `member` of the type `type_symbol`: a Delphi method on its class, a
    /// Fortran binding on its derived type.
    pub fn export_member(
        &mut self,
        type_symbol: impl Into<String>,
        member: impl Into<String>,
        entity: impl Into<String>,
    ) {
        self.members.push(MemberExport {
            type_symbol: type_symbol.into(),
            member: member.into(),
            entity: entity.into(),
        });
    }

    /// Record `edge`, a call that reaches the member `member` of the type
    /// `type_symbol`, declared on it or inherited.
    ///
    /// The engine looks for the member on the type, then on its parents, one
    /// generation at a time, as a compiler looks a method up: the first
    /// generation that offers it decides — one member places the call there,
    /// two or more leave it undetermined. When no generation offers it,
    /// nothing in the tree declares it: the call goes outside, to a parent the
    /// tree does not hold. A type no file declares is outside the tree.
    pub fn link_member_call(
        &mut self,
        edge: CallEdge,
        type_symbol: impl Into<String>,
        member: impl Into<String>,
    ) {
        self.links.push(Link {
            line_number: edge.line_number,
            column: edge.column,
            symbol: type_symbol.into(),
            member: Some(member.into()),
        });
        self.call_edges.push(edge);
    }
}

/// A symbol a file exports, and the entity it names.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Export {
    pub(crate) symbol: String,
    pub(crate) entity: String,
}

/// A call, by its position in its file, and the symbol it names: the symbol
/// itself, or with `member`, that member of the type `symbol`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Link {
    pub(crate) line_number: u32,
    pub(crate) column: Option<u32>,
    pub(crate) symbol: String,
    #[serde(default)]
    pub(crate) member: Option<String>,
}

/// A type a file declares, and the parents it is written to extend.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct TypeExport {
    pub(crate) symbol: String,
    pub(crate) parents: Vec<String>,
}

/// A member a file offers on a type, and the entity it names.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct MemberExport {
    pub(crate) type_symbol: String,
    pub(crate) member: String,
    pub(crate) entity: String,
}

/// What a module's file exports and links, kept with its other facts so the
/// resolution after every file is parsed can read them.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct ModuleLinks {
    pub(crate) exports: Vec<Export>,
    pub(crate) links: Vec<Link>,
    #[serde(default)]
    pub(crate) types: Vec<TypeExport>,
    #[serde(default)]
    pub(crate) members: Vec<MemberExport>,
}

/// An entity, with the fields every language fills the same way: its position,
/// its snippet and the digest `diff` compares, public visibility, and nothing
/// else until the module adds it.
///
/// A module builds its entities through this, so a report reads them exactly
/// as it reads a built-in language's.
///
/// While the engine extracts a file rewritten under a [`PositionMap`], the
/// snippet and the digest are what the file wrote for `node`, read through
/// the map, and `source` is not read. The lines returned are the tree's;
/// once the module is done, the engine places the entity by `node`'s bytes —
/// its first line is that of its first byte, even on a line joined from
/// several of the file's — and drops it when that first byte is the
/// rewrite's own, the rest of its line the file's or not.
///
/// The map is in force on the THREAD that runs
/// [`LanguageModule::extract`]: called from another thread (a pool the
/// module spawns), this function reads `source` by the node's range — the
/// rewrite's text, not the file's — and the entity is placed by its lines.
/// Build entities on the thread `extract` is called on.
pub fn entity(
    name: String,
    qualified_name: String,
    kind: EntityKind,
    file_path: &str,
    node: tree_sitter::Node,
    source: &str,
) -> Entity {
    let (source_snippet, content_digest) =
        super::position_map::snippet_and_digest(node, &qualified_name).unwrap_or_else(|| {
            (
                super::node_snippet(node, source),
                super::node_digest(node, source),
            )
        });
    Entity {
        name,
        qualified_name,
        entity_type: kind,
        file_path: file_path.to_string(),
        line_number: node.start_position().row as u32 + 1,
        end_line: Some(super::node_end_line(node)),
        source_snippet,
        content_digest,
        visibility: Visibility::Public,
        documented: None,
        non_production: None,
        metadata: Default::default(),
        body_features: None,
        entry_point: None,
        parameters: Vec::new(),
        returns_args: Vec::new(),
    }
}

/// A call `caller` makes to `callee` as written, at `node`'s position; the
/// engine resolves it.
pub fn call_edge(
    caller: String,
    callee: String,
    file_path: &str,
    node: tree_sitter::Node,
) -> CallEdge {
    CallEdge {
        caller,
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
    }
}

/// The qualified name of `name` declared in `file_path` inside `scope`:
/// `<file>::<scope>::<name>`, bounded in length as the engine bounds its own.
pub fn qualified_name(file_path: &str, scope: Option<&str>, name: &str) -> String {
    super::qualified_name(file_path, scope, name)
}

/// A registered module, with its grammar read once.
struct Registered {
    module: Box<dyn LanguageModule>,
    grammar: tree_sitter::Language,
}

/// A language a module defines: a handle on its registration.
///
/// Compared, hashed and serialised by NAME. A position in the registry holds
/// only within one binary, and the parse cache outlives the binary that wrote
/// it: by position, one binary's first module would be read back as another's.
#[derive(Clone, Copy)]
pub struct ExternalLanguage(&'static Registered);

impl ExternalLanguage {
    /// The name the module gave its language.
    pub fn name(self) -> &'static str {
        self.0.module.name()
    }

    /// The extensions that select it.
    pub fn extensions(self) -> &'static [&'static str] {
        self.0.module.extensions()
    }

    /// The module's build identity — see [`LanguageModule::version`].
    pub fn version(self) -> &'static str {
        self.0.module.version()
    }

    /// The grammar crate's version.
    pub fn grammar_version(self) -> &'static str {
        self.0.module.grammar_version()
    }

    /// The grammar that parses it.
    pub(crate) fn grammar(self) -> &'static tree_sitter::Language {
        &self.0.grammar
    }

    /// The module itself.
    pub(crate) fn module(self) -> &'static dyn LanguageModule {
        self.0.module.as_ref()
    }

    /// The text the grammar reads for `source`: the module's rewrite, with
    /// its map when it has one, or `None` when it rewrote nothing. A rewrite
    /// in place that moves a position, or a map that does not hold, is
    /// refused with the sentence that says what is wrong.
    pub(crate) fn prepared(self, source: &str, file_path: &str) -> Result<Option<Rewrite>, String> {
        let Some(Prepared { text, map }) = self.module().prepare_mapped(source, file_path) else {
            return Ok(None);
        };
        if text == source {
            return Ok(None);
        }
        let refusal = match &map {
            None => rewrite_refusal(source, &text).map(|why| {
                format!(
                    "{why}; a rewrite must keep the file's length and every line break in place"
                )
            }),
            Some(map) => map.refusal(source, &text).map(|why| {
                format!(
                    "{why}; a position map must move forward through the rewrite and the file, \
                     and stay inside both"
                )
            }),
        };
        match refusal {
            None => Ok(Some(Rewrite::new(text, map, source))),
            Some(why) => Err(format!(
                "language module '{}' rewrote {file_path} before parsing and {why}",
                self.name()
            )),
        }
    }

    /// Everything that changes what this module extracts: its name, its build
    /// and its grammar's. A kept answer is filed under it.
    pub(crate) fn identity(self) -> String {
        format!(
            "{}@{}@{}",
            self.name(),
            self.version(),
            self.grammar_version()
        )
    }
}

impl PartialEq for ExternalLanguage {
    /// The same language when the same name.
    fn eq(&self, other: &Self) -> bool {
        self.name() == other.name()
    }
}

impl Eq for ExternalLanguage {}

impl std::hash::Hash for ExternalLanguage {
    /// Hashed by name, as it is compared.
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.name().hash(state);
    }
}

impl std::fmt::Debug for ExternalLanguage {
    /// Its name.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl serde::Serialize for ExternalLanguage {
    /// Written as its name.
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
}

impl<'de> serde::Deserialize<'de> for ExternalLanguage {
    /// Only a language this binary registered reads back. Anything else is an
    /// error, which the parse cache reads as a miss.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        by_name(&name).ok_or_else(|| {
            serde::de::Error::custom(format!("language module '{name}' is not registered"))
        })
    }
}

/// What a rewrite moved, said as the end of a sentence; `None` when every
/// byte offset and every line break of `original` holds in `rewritten`.
fn rewrite_refusal(original: &str, rewritten: &str) -> Option<String> {
    if original.len() != rewritten.len() {
        return Some(format!(
            "changed its length from {} to {} bytes",
            original.len(),
            rewritten.len()
        ));
    }
    let is_break = |b: u8| b == b'\n' || b == b'\r';
    original
        .bytes()
        .zip(rewritten.bytes())
        .position(|(was, now)| was != now && (is_break(was) || is_break(now)))
        .map(|at| format!("moved a line break at byte {at}"))
}

/// Why [`register`] refused.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RegistrationError {
    /// The name is empty or holds something other than lowercase ASCII
    /// letters, digits and `_` after a first letter.
    InvalidName(String),
    /// The name is a built-in language's, an alias, an extension, or another
    /// module's.
    NameTaken(String),
    /// The extension already selects a built-in language, or another module's.
    ExtensionTaken {
        /// The extension.
        extension: String,
        /// The language it already selects.
        by: String,
    },
    /// The parser refused the grammar: built for another tree-sitter ABI.
    IncompatibleGrammar(String),
    /// Languages were already registered: the set of languages a binary
    /// reads is fixed once.
    TooLate,
    /// The list of languages was read before anything was registered — a
    /// discovery (`list_source_files`) or an analysis ran first, and saw none
    /// of the modules. It is fixed from then on, so registration must come
    /// first; a `muundo_cli::Program` checks the tree in its `before_run`.
    ReadBeforeRegistration,
}

impl std::fmt::Display for RegistrationError {
    /// One sentence naming what was refused.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidName(name) => write!(
                f,
                "language name '{name}' must be lowercase ASCII letters, digits and '_', starting with a letter"
            ),
            Self::NameTaken(name) => write!(f, "language name '{name}' is already taken"),
            Self::ExtensionTaken { extension, by } => {
                write!(f, "extension '{extension}' already selects {by}")
            }
            Self::IncompatibleGrammar(name) => write!(
                f,
                "the grammar of '{name}' was built for another tree-sitter ABI"
            ),
            Self::TooLate => {
                f.write_str("languages must be registered once, before anything reads them")
            }
            Self::ReadBeforeRegistration => f.write_str(
                "the list of languages was read before any was registered: something \
                 discovered or analysed files first and saw none of the modules. Register \
                 first; in a muundo_cli program, check the tree in Program::before_run",
            ),
        }
    }
}

impl std::error::Error for RegistrationError {}

/// The languages this binary registered.
#[derive(Default)]
struct Registry {
    languages: Vec<ExternalLanguage>,
    /// Whether a reader fixed it empty before anything was registered.
    read_first: bool,
}

/// Set once by [`register`], or left empty by the first reader.
static REGISTRY: OnceLock<Registry> = OnceLock::new();

/// Register the languages this binary adds, once, before anything is analysed.
///
/// Refused when a name or an extension is taken, when a grammar does not load,
/// or when the registry was already set or read.
pub fn register(modules: Vec<Box<dyn LanguageModule>>) -> Result<(), RegistrationError> {
    if let Some(registry) = REGISTRY.get() {
        return Err(registry.refusal());
    }
    let registry = Registry::build(modules)?;
    REGISTRY.set(registry).map_err(|_| {
        REGISTRY
            .get()
            .map_or(RegistrationError::TooLate, Registry::refusal)
    })
}

impl Registry {
    /// Why a registration after this one is refused.
    fn refusal(&self) -> RegistrationError {
        if self.read_first {
            RegistrationError::ReadBeforeRegistration
        } else {
            RegistrationError::TooLate
        }
    }

    /// Check every module against the built-in languages and each other, then
    /// keep them for the life of the process.
    fn build(modules: Vec<Box<dyn LanguageModule>>) -> Result<Self, RegistrationError> {
        let mut taken = built_in_claims();
        let mut languages = Vec::with_capacity(modules.len());
        for module in modules {
            claim(&mut taken, module.as_ref())?;
            let grammar = module.grammar();
            if tree_sitter::Parser::new().set_language(&grammar).is_err() {
                return Err(RegistrationError::IncompatibleGrammar(
                    module.name().to_string(),
                ));
            }
            let registered: &'static Registered =
                Box::leak(Box::new(Registered { module, grammar }));
            languages.push(ExternalLanguage(registered));
        }
        Ok(Self {
            languages,
            read_first: false,
        })
    }
}

/// Names and extensions already in use, each with the language holding it.
#[derive(Default)]
struct Claims {
    names: HashMap<&'static str, &'static str>,
    extensions: HashMap<&'static str, &'static str>,
}

/// What the built-in languages hold.
fn built_in_claims() -> Claims {
    let mut claims = Claims::default();
    for language in super::Language::ALL {
        claims.names.insert(language.name(), language.name());
        for extension in language.extensions() {
            claims.extensions.insert(extension, language.name());
        }
    }
    for alias in super::LANGUAGE_FILTER_ALIASES {
        claims.names.insert(alias, alias);
    }
    claims
}

/// Record `module`'s name and extensions, refusing any already held.
fn claim(taken: &mut Claims, module: &dyn LanguageModule) -> Result<(), RegistrationError> {
    let name = module.name();
    if !is_valid_name(name) {
        return Err(RegistrationError::InvalidName(name.to_string()));
    }
    // A name is also a `--languages` token, which may be an extension: a
    // module called `kt` would select Kotlin's files too.
    if taken.extensions.contains_key(name) || taken.names.insert(name, name).is_some() {
        return Err(RegistrationError::NameTaken(name.to_string()));
    }
    for extension in module.extensions() {
        if let Some(by) = taken.extensions.insert(extension, name) {
            return Err(RegistrationError::ExtensionTaken {
                extension: extension.to_string(),
                by: by.to_string(),
            });
        }
    }
    Ok(())
}

/// Lowercase ASCII letters, digits and `_`, starting with a letter: a name
/// that is also a JSON key, a `--languages` token and a file name.
fn is_valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Every language registered, in registration order. Reading it fixes the
/// registry: a later [`register`] is refused.
pub(crate) fn registered() -> &'static [ExternalLanguage] {
    &REGISTRY
        .get_or_init(|| Registry {
            languages: Vec::new(),
            read_first: true,
        })
        .languages
}

/// The [`ExternalLanguage::identity`] of every registered language, in
/// registration order; empty when none is.
pub(crate) fn registered_identity() -> String {
    let identities: Vec<String> = registered().iter().map(|l| l.identity()).collect();
    identities.join(";")
}

/// Every registered language's build identity, by its name — what a report's
/// provenance records.
pub fn registered_versions() -> std::collections::BTreeMap<String, String> {
    registered()
        .iter()
        .map(|l| (l.name().to_string(), l.version().to_string()))
        .collect()
}

/// Every registered language's grammar version, by its name.
pub(crate) fn registered_grammar_versions() -> impl Iterator<Item = (String, String)> {
    registered()
        .iter()
        .map(|l| (l.name().to_string(), l.grammar_version().to_string()))
}

/// The registered language an extension selects.
pub(crate) fn by_extension(extension: &str) -> Option<ExternalLanguage> {
    registered()
        .iter()
        .copied()
        .find(|language| language.extensions().contains(&extension))
}

/// The registered language of this name.
pub(crate) fn by_name(name: &str) -> Option<ExternalLanguage> {
    registered()
        .iter()
        .copied()
        .find(|language| language.name() == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A module that reads Python files under another name.
    struct Renamed {
        name: &'static str,
        extensions: &'static [&'static str],
    }

    impl LanguageModule for Renamed {
        fn name(&self) -> &'static str {
            self.name
        }
        fn extensions(&self) -> &'static [&'static str] {
            self.extensions
        }
        fn grammar(&self) -> tree_sitter::Language {
            tree_sitter_python::LANGUAGE.into()
        }
        fn version(&self) -> &'static str {
            "1"
        }
        fn grammar_version(&self) -> &'static str {
            "0"
        }
        fn extract(&self, _input: &ExtractInput<'_>, _out: &mut FileFacts) {}
    }

    fn module(name: &'static str, extensions: &'static [&'static str]) -> Box<dyn LanguageModule> {
        Box::new(Renamed { name, extensions })
    }

    #[test]
    fn a_new_name_and_extension_register() {
        let registry = Registry::build(vec![module("testlang", &["tlx"])]).unwrap();
        assert_eq!(registry.languages.len(), 1);
        assert_eq!(registry.languages[0].name(), "testlang");
    }

    #[test]
    fn a_name_or_extension_already_held_is_refused() {
        for (modules, expected) in [
            (
                vec![module("python", &["tlx"])],
                RegistrationError::NameTaken("python".into()),
            ),
            (
                vec![module("py", &["tlx"])],
                RegistrationError::NameTaken("py".into()),
            ),
            (
                vec![module("kt", &["tlx"])],
                RegistrationError::NameTaken("kt".into()),
            ),
            (
                vec![module("testlang", &["rs"])],
                RegistrationError::ExtensionTaken {
                    extension: "rs".into(),
                    by: "rust".into(),
                },
            ),
            (
                vec![module("one", &["tlx"]), module("two", &["tlx"])],
                RegistrationError::ExtensionTaken {
                    extension: "tlx".into(),
                    by: "one".into(),
                },
            ),
            (
                vec![module("one", &["a"]), module("one", &["b"])],
                RegistrationError::NameTaken("one".into()),
            ),
        ] {
            assert_eq!(Registry::build(modules).err(), Some(expected));
        }
    }

    #[test]
    fn a_name_that_cannot_be_a_key_is_refused() {
        for name in ["", "Fortran", "9lang", "for-tran", "for tran"] {
            assert_eq!(
                Registry::build(vec![module(name, &["tlx"])]).err(),
                Some(RegistrationError::InvalidName(name.into())),
            );
        }
    }
}
