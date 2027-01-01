# Reference

Operational reference for `muundo-core`, the Python module, `muundo`
and `muundo-server`. For a first run, see
[Getting Started](GETTING-STARTED.md); for what Muundo deliberately does not
do, see [Design decisions](DESIGN-DECISIONS.md).

## Languages

Fifteen tree-sitter grammars, fourteen languages — `typescript` and `tsx` are
separate grammars for the same language:

```
python  javascript  typescript  tsx  rust  go  java
csharp  c  cpp  ada  kotlin  arkts  php  yaml
```

Those are the exact strings the `languages` option accepts. The authoritative
list is what your build reports:

```sh
muundo info | jq -r '.data.supported_languages[]'
```

Ada and C are not decoration. They are what avionics, rail and medical device
code is written in, and they are usually the languages an analysis tool skips.

### What each language gives

Each row is computed, not written: a two-file program per language
(`core/tests/fixtures/languages/`) where one file imports the other, a type
extends one of the other's, and a function calls `helper`, which is documented
and branches once. A test analyses each program and fails the build when this
table says something the engine does not do.

| Column | `yes` means |
|---|---|
| Declarations | Functions, methods and types become entities |
| Parameters | A function's parameters are listed by name |
| Imports in the tree | An import of another file of the tree resolves to that file (`in_tree`) |
| Calls across files | A call to a function of another file is placed on it (`in_tree`) |
| Inheritance | `extends` / `implements` is an edge — and the language's own form: Rust's `impl Trait for Type`, Go's embedded struct, Ada's derived type |
| Complexity | Cyclomatic complexity counts the branch |
| Documentation | The language's doc comment above a declaration sets `documented` |
| Reachability | A walk from the program's entry point reaches `helper` |

<!-- language-matrix:begin -->
| Language | Declarations | Parameters | Imports in the tree | Calls across files | Inheritance | Complexity | Documentation | Reachability | Where it stops |
|---|---|---|---|---|---|---|---|---|---|
| Python | yes | yes | yes | yes | yes | yes | yes | yes | `getattr`, a value whose type nothing writes |
| JavaScript | yes | yes | yes | yes | yes | yes | yes | yes | No types: a call on a receiver nothing types stays `undetermined` |
| TypeScript | yes | yes | yes | yes | yes | yes | yes | yes | Types the source writes are read; types the compiler would infer are not |
| TSX | yes | yes | yes | yes | yes | yes | yes | yes | As TypeScript |
| ArkTS | yes | yes | yes | yes | yes | yes | yes | yes | As TypeScript |
| Rust | yes | yes | yes | yes | yes | yes | yes | yes | Macros are not expanded; a trait method called through a generic is not placed |
| Go | yes | yes | yes | yes | yes | yes | yes | yes | A call through an interface is not placed on its implementations |
| Java | yes | yes | yes | yes | yes | yes | yes | yes | Reflection; an overload is told by the argument types the call writes |
| C# | yes | yes | yes | yes | yes | yes | yes | yes | `dynamic`; an overload is told by the argument types the call writes |
| Kotlin | yes | yes | yes | yes | yes | yes | yes | yes | A type the compiler infers through several calls |
| C | yes | yes | yes | yes | n/a | yes | yes | yes | The preprocessor does not run; a header reached through `-I` is `outside` |
| C++ | yes | yes | yes | yes | yes | yes | yes | yes | Templates, overloads and argument-dependent lookup are partly placed — see the measured share |
| Ada | yes | yes | yes | yes | yes | yes | no | yes | A comment beside a declaration is not read as its documentation; Ada has no doc-comment syntax |
| PHP | yes | yes | yes | yes | yes | yes | yes | yes | A class's file is the one the nearest `composer.json`'s PSR-4 map names, else the file its namespace ends in; `classmap` and `files` entries are not read. `require` and `include` are not imports. Names are compared without their case, as PHP does. A call through `__call`, `__callStatic` — Laravel's facades — or the service container is not followed, and PHPDoc types are not read. Measured against each project's own test run, in [What has been measured](MEASUREMENTS.md#php-by-its-own-test-run) |
<!-- language-matrix:end -->

C has no inheritance, hence `n/a`. How often a call is
placed on the right declaration, per language and against a compiler, is in
[What has been measured](MEASUREMENTS.md).

**YAML has no row because it has no column to fill.** A YAML file is read for
its shape: every top-level key of a mapping becomes a `module` entity, and so
does each key one level beneath it, with a dotted qualified name
(`services.web` in a `docker-compose.yml`, a job of a workflow). Deeper keys
are not entities, a top-level sequence has none, and a YAML file has no
imports, calls, parameters, inheritance, complexity or documentation — so every
column of the matrix would read `no`, and reachability has nothing to walk. The
keys are there for a structural rule to ask which services or jobs a file
declares.

### `.h` is C or C++, and only its content says which

Both languages use it, and it is the most common extension for a C++ header. So
muundo decides from the file: a `.h` containing `namespace`, a class, or an
inline method is parsed as C++; anything ambiguous stays C.

**The language filter follows that decision, not the extension.** A `.h` is
discovered under `--languages c` and under `--languages cpp` alike — at that
point nothing has read it — and once the content has settled the question, the
filter is applied again to the answer. So a C++ header is in a `cpp` run and not
in a `c` run, and a plain C header the other way round. Naming either language
never means "and some of the other one".

### C and C++ are read through their macros

A macro the preprocessor would expand is one tree-sitter cannot see through:
`MODELICA_EXPORT void f(void) {…}` is a declaration with a stray word in front
of it, an `#if` whose branches each open a brace unbalances the file, and
the function and everything its error swallowed are lost. muundo reads a C or
C++ file in the order below. Every rewrite replaces bytes by spaces, line
breaks kept, so a position in the repaired reading is a position in the file
and every extractor reads the text of the original.

1. **Both branches of every `#if` are read as one**, and that reading is kept
   only when it has fewer errors than the file as written. C++ is also read
   with the macros that open or trail a declaration blanked; the reading with
   the fewest errors wins.
2. **Decoration macros are blanked, by the tree-wide `#define` table.** A name
   is decoration when EVERY `#define` of it, anywhere in the analysed tree,
   has a body made only of storage and function specifiers, calling
   conventions, `extern "C"`, `__declspec(…)`, `__attribute__((…))`, `[[…]]`
   and other decoration macros — an empty body counts. One definition that is
   anything else (`#define N 4` beside `#define N`) leaves the name alone.
   Every use of the name is blanked, kept unless the errors rise.
3. **What still does not parse is repaired in place, one error at a time**,
   first to last. Each error is offered rewrites local to its own lines — an
   `#if` chain reduced to one branch, the arguments of a macro call that are
   not an expression blanked, the macros that open or trail a declaration
   blanked — and the one that removes the most errors is kept. An error no
   rewrite lessens is left, and the loop goes on to the next.

A rewrite is kept only when it removes errors, **loses no call the file had
already read**, and does not shrink the bytes read as function bodies by more
than 5 %: blanking a whole `#if` branch makes its errors vanish, and the code
with them. Among rewrites that remove the same errors, the one that reads more
function bodies wins. The inside of a macro call that itself calls something is
never blanked. The repair makes at most 64 parses of a file beyond the readings
of step 1. A file that still has errors after it is named under
`parse_recovery` in `partial_analysis`, as before.

**A constructor the class only declares is placed at its definition.** A
construction — `Status s;`, `new X(a)`, `fmt::file(path, oflag)` — that
resolves to its class reaches the class's constructor instead, where the tree
declares exactly one; a class with several constructors, or none written,
stays the answer. When the class only declares it and another file defines it,
the definition is the answer, as clang names it: `os.cc`'s `file::file`, not the
class's span in `os.h`.

**A member defined away from a specialised template is not where a call on a
dependent receiver lands.** A call placed `in_tree` on a class template the
tree specialises — the class, its constructor or a member — or on a member
defined away from one (`fmt::formatter<incomplete_type>::format` in a test
file) goes back to `undetermined`: the template arguments pick which
declaration runs, and the analysis files every specialisation under the
primary's name.

**Operators are placed only where the left operand's type is written and is not
dependent.** `a(3)` where `a` is written `Adder a;` and `Adder` declares one
`operator()`; a binary operator (`+ - / % == != < > <= >= && || | ^ << >>`) or a
compound assignment (`+= -= *= /= %= &= |= ^= <<= >>=`) whose left operand is a
plain name, `this` or `*this`, where that type declares one such member; and a
free `p1 < p2`, where exactly one free operator of the tree takes the class as
its first parameter and the class declares no member of the name. These are
placed `written_type`. Left open — `undetermined` — are:

- an operand whose type is `auto`, or not written: nothing says which class
  to ask;
- anything inside a template: the operands are the instantiation's;
- an overloaded operator, where the class declares the name more than once, or
  a free operator takes the same left operand as well as a member;
- an operator written inside the arguments of a macro whose name is in
  CAPITALS (`CHECK(it == j.end());`): the macro may take the expression apart
  and run the operator somewhere else;
- binary `*` and `&`, because the unary `operator*` and `operator&` are named
  the same and nothing downstream tells the two apart.

### Languages defined in another crate

A binary built on `muundo-core` can read languages the engine does not ship.
Each one is a `LanguageModule` (in `muundo_core::languages`), registered once
before the first analysis:

```rust
use muundo_core::languages::{register, ExtractInput, FileFacts, LanguageModule};

struct Fortran;

impl LanguageModule for Fortran {
    fn name(&self) -> &'static str { "fortran" }
    fn extensions(&self) -> &'static [&'static str] { &["f90", "f95", "f03"] }
    fn grammar(&self) -> muundo_core::languages::tree_sitter::Language { /* … */ }
    fn version(&self) -> &'static str { /* version + a fingerprint of the module's sources */ }
    fn grammar_version(&self) -> &'static str { "0.5.1" }
    fn extract(&self, input: &ExtractInput<'_>, out: &mut FileFacts) { /* … */ }
}

register(vec![Box::new(Fortran)])?;
```

`extract` fills four lists — entities, dependencies, call edges, module-scope
use-def chains — and the complexity of each function.
`languages::entity`, `languages::call_edge` and `languages::qualified_name`
build the first three the way the built-in extractors do, so `diff` and
`verify` read them alike, and
`muundo_core::metrics::cyclomatic::count_decisions` counts a complexity.

**Module imports.** The default import rule remains case-sensitive path/stem
matching. `LanguageModule::case_insensitive_file_stem_imports` opts into
ASCII-insensitive full path-segment/file-stem matching. A language whose imports
name declarations instead can opt into `LanguageModule::declared_module_imports`
with `ModuleNameCase::Exact` or `ModuleNameCase::AsciiInsensitive` and offer each
actual same-file `EntityKind::Module` under its importable name with
`FileFacts::export(name, qualified_name)`. A unique matching file of that
registered language is `in_tree`; missing or ambiguous names are `unresolved`,
without guessing from a filename. Only real module exports, not callable or
dangling exports, are indexed. `LanguageModule::is_known_external_import`
can explicitly identify a standard-library or other known external name.
In declared-module mode a real local declaration wins, ambiguity remains
`unresolved`, and a known external name is `outside` only in the absence of
local evidence. An explicit file operand (a path or name with an extension)
can also resolve to an exact source-relative or absolute file of that language,
never a guessed stem or unrelated basename. Other import policies retain the
known-external override. The hook supplies no paths and the engine never
delegates an in-tree placement.

For declared-module adapters that also provide qualified inheritance names,
`LanguageModule::qualified_type_references` opts into report-only resolution
of previously unclassified `Extends` edges. The defining file must offer a
real Class/Struct/Interface under the full name with
`FileFacts::export("Module.Type", actual_type_qualified_name)` in addition to
its real module export. Only an unambiguous module qualifier and exact type
export in the same file yield `in_tree`; missing or ambiguous qualified names
stay `unresolved`. Bare type references and existing adapter classifications
are unchanged; the raw target is retained and these hierarchy edges remain
excluded from file coupling and cycle metrics.

A separate `LanguageModule::imported_type_references` opt-in permits a bare
`Extends` reference only when every actual import of the source file uniquely
names a declared local module and exactly one of those modules exports the
matching full type. A local type of the same name, an imported declaration
without unique export proof, a missing/external module, or competing imported
types leave the bare reference unresolved. The engine does not look for
homonyms elsewhere in the tree. The dependency `target` remains the bare
name as written; only `resolved_target` and `resolution` are supplied.

**Every type of the report is `#[non_exhaustive]`.** `Entity`, `CallEdge`,
`Dependency`, `UseDefChain`, `EntityKind`, `CallResolution`, `Placement` and
every other type of `muundo_core::models` can gain a field or a variant in a
0.1.x release without breaking a module. A module therefore builds a value
through a constructor — `languages::entity`, `languages::call_edge`,
`Entity::new`, `CallEdge::new`, `Dependency::declared`, `UseDefChain::new`,
`ArgumentFlow::new`, `BodyFeatures::default()` — and sets the public fields
after; a `match` on an enum of the report ends with a `_` arm.

`AnalyzeOptions` is the exception, on purpose: it is built with
`..Default::default()` — `AnalyzeOptions { root, languages,
..Default::default() }` — and a field added in 0.1.x is compatible only for a
caller written that way; one that names every field stops compiling. It is
deliberately not `#[non_exhaustive]`, which would forbid that syntax outside
the crate.

**A module can rewrite a file before its grammar reads it.**
`LanguageModule::prepare(source, file_path)` returns the text the grammar
parses instead, or `None` — the default — to parse the file as written: a
fixed-form Fortran file whose column-1 `C` becomes `!` and whose columns past
72 become blanks, a Delphi `{$IFDEF}` branch the define set leaves out,
blanked. The rewrite must keep every position:

| The rewrite | What the engine does |
|---|---|
| the same length in bytes, every `\n` and `\r` where it was, and no other byte made one | parses it; `ExtractInput::source` is the rewrite, `ExtractInput::original` the file as written, and every node's range is a range of both |
| any other length, or a line break moved, added or removed | refuses it: the file is in `skipped_files` as `parse_error`, the sentence naming the module and what moved |

The file keeps its own text: its digest in `file_hashes`, the snapshot id and
`verify` are the file's, and a snippet built from `ExtractInput::original` is
what the file says. A rewritten file is not read in part — only a syntax error
left in the rewrite is, as in any file. The parse cache files a rewritten
file's facts under the digest of the rewrite as well as of the file, so the
same bytes rewritten two ways — under two define sets — are never answered
with each other's facts.

**A rewrite of another length comes with a position map.**
`LanguageModule::prepare_mapped(source, file_path)` returns a `Prepared`:
`Prepared::in_place(text)`, held to the rule above — the default, which is
`prepare`'s rewrite — or `Prepared::mapped(text, map)`, which may add, remove
and move bytes and line breaks: fixed-form Fortran read as free form, where a
joined continuation adds ` &` to the line before it and what is past column
72 is dropped; a fragment read as `module m__frag\n` + the file +
`\nend module\n`. The `PositionMap` says where each byte of the rewrite came
from, as anchors in the order of the rewrite, each starting a stretch that
runs to the next: `copied(rewritten, original)` — from that byte of the
rewrite on, each byte stands for the file's byte at the same distance from
`original`, whatever it was rewritten to — or `inserted(rewritten)`, text of
the rewrite's own. What the file holds between two copied stretches was
removed.

| The map | What the engine does |
|---|---|
| starts at byte 0 of the rewrite, moves forward through it, its copied stretches move forward through the file and stay inside it, no anchor splits a character | parses the rewrite, the module extracts from it, then every position it reported is brought back to the file (below) |
| empty, not starting at 0, going back in the rewrite or in the file, reaching past the end of either, or splitting a character | refuses it: the file is in `skipped_files` as `parse_error`, the sentence naming the module and what is wrong |

Under a map, `ExtractInput::source` is the rewrite, and every position the
module reports is one of it, as the tree gives it. Once it has extracted, the
engine brings back to the file the lines and columns of entities (with their
body features), call edges and their links, dependencies, module chains and
boundary contracts, and the first line of a recovered parse:

- a call — it has a column — lands on the file's line and column exactly;
- an entity built with `languages::entity` is placed by its node's bytes:
  its first line is that of its first byte, even on a line joined from
  several of the file's;
- a line alone — a dependency, a chain, an entity built by hand — is read
  where the line starts: on the file's line of that line's first byte the
  file wrote, so on a joined line, on the first;
- a fact that STARTS in inserted text — the wrapper's `module m__frag`, a
  function the rewrite wrote at the start of the file's first line — has no
  place in the file and is dropped, with the complexity and the exports that
  name a dropped entity; one that ENDS there ends on the file's last line
  before it;
- a call of the file made by a dropped entity — the file indented into the
  wrapper's body — is given to the innermost entity of the file enclosing
  it, else to `<file>::<module>`. Qualified names are the module's: it
  leaves the wrapper's scope out of them (`m__frag::f` names a scope the
  file does not hold);
- the map is in force on the thread that runs `extract`: `languages::entity`
  called on another thread reads the rewrite's text and places by lines;
- `languages::entity` reads the snippet and the digest from the file through
  the map, whichever text it is handed: what the file wrote from the
  entity's first byte to its last, what the rewrite removed between them
  included.

A file read through a map keeps no syntax tree after it is read. Its own
text, digest, snapshot id and `verify` are the file's, as for a rewrite in
place. The parse cache files its facts under the file's bytes, the module's
identity, the rewrite and its map, so one text mapped two ways is two
parses.

**A module can resolve its calls across files as a linker does.**
`FileFacts::export(symbol, entity)` offers an entity of the file under a
symbol — a COBOL program under its `PROGRAM-ID`, a Fortran procedure under
`module::procedure` — and `FileFacts::link_call(edge, symbol)` records a call
that reaches whatever the tree exports under that symbol. Once every file is
read, each linked call is decided by the exports of its language alone:

| Exports of the symbol | The call |
|---|---|
| one | `in_tree` on that entity, placed `linked`; `wrote` keeps the name the source used when it differs |
| none | `outside`, placed `nothing_declares_it` |
| two or more | `undetermined` |

The file names do not count, and neither does the general resolution's answer
for that call.

**A call can name a member of a type, inherited or not.**
`FileFacts::export_type(symbol, parents)` declares a type with the parents
the source writes for it, `FileFacts::export_member(type, member, entity)`
offers an entity as a member of a type, and
`FileFacts::link_member_call(edge, type, member)` records a call to that
member — a Delphi `x.Area` on an `x` declared a `TShape`. The member is
looked up on the type, then on its parents, one generation at a time:

| The first generation that offers the member | The call |
|---|---|
| offers one | `in_tree` on that entity, placed `linked` |
| offers two or more | `undetermined` |
| none does | `outside`, placed `nothing_declares_it`: the member is on a parent the tree does not hold, or the type itself is not in the tree |

The callee the call wrote is kept when it is not placed.

**From then on the language is one of the list.** Its extensions are
discovered, its name is accepted by `--languages`, `muundo info` lists it, and
every report, metric, hotspot, diff, architecture check and snapshot covers its
files. What the module does not provide falls to rules the engine already has:

| What | Without anything more from the module |
|---|---|
| A call | Linked calls as above. Otherwise resolved within its file and by name; a bare call reaches another file only when the caller's file imports it — an `imports` edge that resolves to that file — and only when one imported file declares the name; otherwise it stays `undetermined` or `outside`, never placed on a guess |
| An import | Resolved by the file it names, when exactly one file of the tree has that name |
| Documentation | What the module wrote in each entity's `documented`; left unset, the entity is not assessed |
| Architecture | The language belongs to no family, so the checker assumes it can call anything |

Registration is refused when a name or an extension is taken — by a built-in
language, an alias, an extension, or another module — when the grammar was
built for another tree-sitter ABI, or once anything has read the list of
languages. It happens at compile time, in the binary that links the module:
there is no loading of a shared library at run time.

**Register first, then look at files.** Anything that discovers or analyses
files — `discover_source_files`, `analyze` — reads the list of languages, and
reading it before `register` fixes it with none of the modules: their files
are not discovered, and `register` is then refused with
`ReadBeforeRegistration`, not with the `TooLate` of a second registration. A
program built on the command line checks the tree in `Program::before_run`,
which runs after the registration (see
[The command line is also a library](#the-command-line-is-also-a-library)).

## What a report carries

| Field | What it is |
|---|---|
| `entities` | Functions, methods, types — with file, line, qualified name, and the parameters a callable declares |
| `call_edges` | Caller → callee, resolved where the callee is unambiguous. A callee is a NAME — see below |
| `metrics_by_entity` | Cyclomatic complexity, fan-out, size, per entity |
| `dependencies` | Module and package edges — with what became of each target |
| `reachable_from_entry` | What is actually reachable — dead code shows up as absence |
| `fragility`, `hotspots` | Composite risk scores over the graph |
| `risk_index` | A second combined score with its four components published separately — complexity, coupling, cycles, documentation. Absent under the `fragility` fast plan, which does not measure complexity |
| `doc_coverage`, `entities[].documented` | What share carries documentation, and which ones |
| `production`, `entities[].non_production` | The same documentation share and `risk_index` over production code only, and which entities were left out (tests, specs, fixtures, examples) and why |
| `dependency_cycles` | Each import cycle, by the files that form it |
| `bridge_nodes` | The joints between subsystems — PyO3 classes and methods bridging Rust and Python |
| `boundary_contracts` | Asked for with `--boundary-contracts`, empty otherwise: the HTTP routes and database tables each file names, one row per place — `kind`, `method`, `value`, `file_path`, `line_number`. See [Boundary contracts](#boundary-contracts-routes-and-tables) |
| `file_hashes`, `analyzer_provenance` | What was read, by which analyzer version, with which options — and by which program, when not `muundo` itself |
| `config_inputs` | The `tsconfig.json` / `jsconfig.json` files that decided how imports resolved, each with its own hash |
| `config_selections` | How the nearest one was decided, per source directory: the places that held nothing, and the file that won |
| `skipped_files` | Files that were never read — parse failure, undecodable bytes, outside the root. Each carries a `reason_code` |
| `partial_analysis` | Stages that stopped early on files that WERE read, because a limit was reached or the parser had to recover from a syntax error. A note about one file names it in `file` |
| `is_complete` | Both of the above empty. Derived, so you do not reproduce half the rule |
| `completeness` | The same answer in the JSON, for a program: `state` (`complete` or `incomplete`) and each gap counted under its code. See [Completeness](#completeness) |

### What a function accepts, and whether it read it

A Python lambda is an entity named `<lambdaN>`, N its place among the file's
lambdas in source order: a call on the name it is bound to, or on the parameter
a caller passed it to, reaches it. It carries no parameters and is not assessed
for documentation.

`entities[].parameters` is the declared parameter names, in source order, for
every language muundo reads. The receiver is never in the list: `self`, `this`
and `&self` are not parameters.

`body_features.parameter_uses` is the other half — one entry per named
parameter, with the lines where the body reads it. **A parameter the body never
reads has an entry with an empty `use_lines`.** Absent and empty are different
answers on purpose.

```python
for e in report.entities:
    for u in (e.body_features.parameter_uses if e.body_features else []):
        if not u.use_lines:
            print(f"{e.name} takes {u.variable} and never reads it")
```

A parameter reached only through a field — `options.retries` — counts as read:
the record is of the identifier, not the whole path.

**Two empties, two meanings.** An empty `parameters` means muundo did not
record any, never that the function takes none; an empty `parameter_uses` means
the pass did not run for that definition. A rule built on either must say
nothing when the list is empty, or it flags every function at once.

### The fields of an entity, a dependency and a score

The families are above; these are the fields inside them that do not explain
themselves.

| `entities[]` field | What it says |
|---|---|
| `end_line` | The last line of the declaration, 1-indexed, with `line_number` its first. Absent where the extractor cannot cheaply tell, as for some YAML mappings |
| `visibility` | `public`, `private` or `protected`, from the declaration's modifier, or from the naming convention where the language has none (a leading underscore in Python). `public` is also what is read where nothing says otherwise, so it does not prove the author meant it |
| `parameters` | The declared parameter names, in source order — see [What a function accepts](#what-a-function-accepts-and-whether-it-read-it). An empty list means none were recorded |
| `metadata` | An object of facts an extractor adds to the entity. The keys are below |

`metadata` is open: an extractor adds a key where it has something to say, so
read it by key, and ignore the keys you do not know. An absent key means
"not said".

| `metadata` key | On | Holds |
|---|---|---|
| `fields` | a struct, class, interface or record | the names of its data members, in declaration order |
| `variants` | an enumeration | the names of its variants |
| `parameters` | a Python function | one object per parameter: `name` (`*args` and `**kwargs` included), `type` (the annotation as written), `default` (as written), and `splat: true` for the two starred forms. A member that is absent is not written |
| `decorators` | a Python function or class | the decorators written above it, as text |
| `test_context` | a Rust item under `#[test]` or in a `#[cfg(test)]` module | `true`: the entity's `non_production` reads `test_attribute` |
| `lexical_local` | a C# local function | `true`: nameable only from the body that declares it, so it is never an entry point |
| `anonymous`, `own_this`, `literal_this`, `closed_holder` | a closure, and what runs it | see [A closure is an entity](#a-closure-is-an-entity) |

**`fragility.risk_factors`** is advisory text beside the score, one sentence for
each input past its trigger: an average fan-out over 10, any dependency cycle,
documentation coverage under 30 %, and an entity with a fan-out over 20 (a
possible god object). None of them changes `score`. `risk_index.risk_factors`
does the same for the four components: each at or above 0.5 is named, as
`documentation at 0.82 of 1.00`.

**`dependencies[].strength`** is `strong`, `weak` or `circular`. Every edge this
build writes is `strong`: the other two are in the vocabulary because a reader
must accept the whole enum, and nothing sets them. An import cycle is in
`dependency_cycles`, not on its edges.

**`body_features`** holds what the body of a function or method says, one field
per signal, each written only when it is not empty or zero. Which languages
fill which signal differs, so **absent means "not recorded", never "none"**.

| `body_features` field | What it says |
|---|---|
| `regex_literals` | Each regular expression the body writes: `pattern` (cut at 200 characters), `flags` (omitted when there are none), `line`, and `origin` — `literal` for `/…/flags`, `compile_call` for `re.compile("…")` or `regexp.MustCompile("…")`, `new_regexp` for `new RegExp("…")` |
| `loop_count` | How many `for`, `while` and `loop` constructs the body holds |
| `loop_spans` | The `start_line` and `end_line` of each of them, header included, in source order |
| `is_async` | The function is declared `async`. `false` is also what a language with no `async`, or an extractor that does not read it, gives |
| `recursive` | The body calls a callee with the function's own name, in the same file — direct recursion, by name |
| `numeric_comparisons` | How many `<name> <operator> <number>` comparisons the body makes, a sign that a bound is checked |
| `swallowed_exceptions` | How many `try`/`except` or `try`/`catch` handlers are empty, or only `pass`, `continue` or `return None` |
| `use_def_chains` | One entry per local variable: `variable`, `def_line` (its first definition), `use_lines` (ascending, empty when it is never read), and `def_contains` — every identifier of the expression it was defined from, at any depth, a member access recorded as its full path beside its base. An empty `def_contains` is a literal, or an extractor that does not fill it. Keyed on the whole access path: `p.count` is a variable, `p` is not |
| `argument_flows` | One entry per call: `callee` as written, `line`, `positional` (the name of each argument that is a plain identifier, `null` for the rest), `positional_contained` (every identifier inside each argument, at any depth), and `keyword` (`{parameter: identifier}` for keyword arguments that are one) |
| `parameter_uses` | One entry per named parameter, shaped as a `use_def_chains` entry: the lines where the body reads it. Empty `use_lines` is a parameter never read — see [What a function accepts](#what-a-function-accepts-and-whether-it-read-it) |

### Which files are analysed

Only ignore rules that travel with the analysed tree are applied; machine-local
git rules are not.

The walk honours what is checked out with the tree: `.gitignore` and `.ignore`
files **inside** the analysed root, and hidden files are skipped.

It deliberately ignores rules that live on the machine rather than in the
repository — the user's global gitignore, `.git/info/exclude` (which is per
clone and never committed), and `.gitignore` files in directories **above** the
analysed root.

The reason is that a report names the files it read and hashes them, and
`verify` re-reads that list. Both are worthless if the list depends on who ran
it. A file the walk never yields is not a file that was skipped, so
`skipped_files` stays empty and the report reads as complete while whole files
are missing.

There is no option to turn the local rules back on. It would be an option to
make a report unreproducible, and the person who most needs the guarantee is
the one least likely to know it had been switched off.

### Which parser produced it

`analyzer_provenance` names the muundo version, the tree-sitter runtime and the
grammar version of every language, so two reports can be told apart by what
parsed them.

The versions are the ones the build actually resolved — **patch level
included**. That matters: a grammar patch changes what the parser sees, so
`0.25.10` and `0.25.11` can disagree about the same file. A grammar muundo patches in a vendored copy says so in its version:
`typescript`, `tsx` and `arkts` read `0.23.2-muundo.1` and `0.3.0-muundo.1`,
`kotlin` reads `1.1.0-muundo.2`.

muundo pins the runtime and every grammar exactly (`=x.y.z`), and the
published `muundo-core` carries those pins: a program that depends on it
builds the same grammars whatever its own `Cargo.lock` says, and its reports
name the same versions. A grammar moves only with a muundo release.

A binary that registered [languages of its own](#languages-defined-in-another-crate)
lists each module's grammar in `grammar_versions` under the language's name,
and the module's own build in `language_modules`. Both enter the
[snapshot id](#one-name-for-one-analysis); a report made with no module has
no `language_modules` and keeps the id it had.

`analyzer_provenance.program` names the binary that made the report when it
is a program built on the engine rather than `muundo` itself:

```json
"program": {"name": "my-analyzer", "version": "1.0.0",
            "details": {"application": "Ledger"}}
```

`name` and `version` are the program's; `details`, absent when empty, holds
what the program records about the run — the licence it runs under, say. A report made by `muundo`, `muundo-server`, `muundo-mcp`, the
Python module or a library call has no `program`. It is **not** in the snapshot
id: the same engine, grammars and language modules over the same bytes and
options make the same analysis whichever binary links them, and what a
program adds that changes the reading — a language module — is in the id
already. The field ships with 0.1.0, so every published reader accepts it:
`analyzer_provenance` refuses a field it does not know.

### How the report was made

`analyzer_provenance.configuration` records the options the analysis actually
ran with. Read it before concluding anything from an empty field.

Without it, two reports that say completely different things are the same
document. `--languages rust` on a Python project gives no entities; so does an
empty directory. `include_call_graph: false` gives no call edges; so does a
project where nothing calls anything.

| Field | What it says |
|---|---|
| `languages` | The filter, lowercased and de-duplicated. **Empty means every grammar was tried** — not "no language matched" |
| `include_call_graph` | Whether the edge list was serialized. The graph is always built; `false` explains an empty `call_edges` |
| `include_doc_coverage` | Whether documentation coverage was computed |
| `boundary_contracts` | Whether `--boundary-contracts` was on. Without it, an empty `boundary_contracts` says "nobody asked", not "this code names no routes" |
| `bind_unique_names` | Whether `--bind-unique-names` was on: whether `x.m()` may bind to the only declaration named `m`. It changes what `in_tree` means, so it is recorded and `verify` replays it |
| `ts_stateflow_strategy` | `evidence` or `inversion` |
| `plan` | `full` or `fragility`. The fast plan skips call edges, metrics, hotspots and reachability |
| `max_file_size`, `max_total_bytes`, `max_file_count` | The ceilings in force. A file over the first is in `skipped_files` |
| `max_call_text_bytes` | The call text one file may keep. Written only when it is not the default (64 MiB); a file that reached it is in `partial_analysis` |
| `containment_root_supplied` | Whether a containment root was given |
| `cross_filesystem` | Whether the walk went down through a filesystem boundary nested in the tree, analysing a mounted subtree instead of skipping it. `muundo` never sets it; the server does under [`MUUNDO_ALLOW_SHARED_WORKSPACE`](#muundo_allow_shared_workspace). A report from before it was recorded reads `false` |

**The containment root itself is not recorded.** It is an absolute path on the
machine that ran the analysis, and every other path in the report is made
relative precisely so that machine does not travel with the report.

#### Verifying a report analysed under a wider boundary

A report with `containment_root_supplied: true` was produced with a containment
boundary WIDER than the analysed root — the HTTP server does this, authorising a
request against a workspace base and analysing a project beneath it. Import
resolution then walks up to that boundary, so reproducing the report faithfully
means giving the boundary back.

The report never carries it — it is an absolute path on the analysing machine,
and recording it would defeat the point of every other path being relative. So
the operator re-supplies it with `--workspace-base <DIR>`:

```
muundo verify --report r.json --root ./project --workspace-base /srv/workspace
```

`verify` canonicalises the boundary and the root, proves the root is beneath the
boundary, and replays the analysis with that boundary in force. It refuses
(`invalid_root`, exit `2`) when a report needs a boundary and none was given, or
when the given boundary does not contain the root. A report with
`containment_root_supplied: false` ignores the flag and verifies against the
analysis root, unchanged.

### One name for one analysis

`snapshot_id` is a BLAKE3 digest of everything that decided the report: the
digest of every source file read, of every configuration consumed, the places a
configuration had to stay absent, the options the analysis ran with, and the
engine and grammar versions that ran them.

It is deliberately NOT a digest of the report. What was found is not in it, so
two reports that disagree at the same id are exactly the interesting case. The
clock is not in it either, nor the analysed directory's name: the same build
over the same bytes gives the same id at any path and at any hour, which is what
lets two runs be compared, cached or referred to without carrying the document.
Nor is the program that ran the engine (`analyzer_provenance.program`): a
language module it registered is.

**A Git revision is not this.** It is context to attach beside it. An
uncommitted tree has no revision, and one revision analysed with two option sets
is two snapshots. Identity comes from what was read.

`verify` checks that the id a report carries is the id of that report's own
inputs, before it opens anything. An edited manifest and an untouched id no
longer agree, and saying so costs no file access.

### The root must not change while the analysis runs

muundo proves the analysis root is inside the containment boundary before it
opens anything, and proves it is still the same directory immediately before
the walk begins. Discovery then walks BY PATH — it hands the walker a path, not
an open directory — so the instant between that last proof and the first
directory open is not covered. A root replaced in that instant is walked as its
replacement.

What still holds, and it is the part that decides what ends up in a report:
**every file the walk finds is resolved and re-checked against the boundary
before it is read.** A replacement changes which files are offered, never which
ones are accepted. Nothing outside the boundary is read, hashed or reported.

So if the root sits on storage somebody else can change while muundo is
running — a network mount, a shared volume, a directory the analysed code can
itself write to — keep it unchanged for the duration. Otherwise the set of files
considered is whatever the tree happened to be at each moment, even though every
file in the report is still one that was inside the boundary.

```python
config = report.provenance.configuration
if config.languages:
    print("only looked at:", config.languages)
```

In Rust it is `report.configuration()`.

**A report that does not carry the block is UNKNOWN, not default.** One from a
version that pre-dates the field still reads, and the block is absent —
`report.configuration()` in Rust and `report.provenance.configuration` in Python
both answer nothing. Filling it with defaults would answer a question nobody
answered: a run made with `--languages rust` and one made with no filter would
both come back saying no filter.

```python
config = report.provenance.configuration
if config is None:
    print("this report does not say how it was made")
```

### Documentation, and cycles, are answers rather than scores

`entities[].documented` says whether that entity carries a docstring or a doc
comment; `doc_coverage` is the share of assessed entities that do. Both are
absent when the analysis ran with `include_doc_coverage: false` — absent means
nobody looked, and is never the same as zero.

`dependency_cycles` lists each import cycle by the files that form it.

They were computed and dropped. The per-entity verdict fed one term of the
fragility score and nothing else, so a coverage figure raised the obvious
question — which entities? — and the report had no answer; a consumer had to
re-parse every file and re-implement the rule. The cycle detector returns the
members, and the report said "2 dependency cycle(s) detected", which is a number
nobody can open.

**`entities[].description` and `entities[].dependencies` are gone.** No
extractor in any language ever filled either, measured across five codebases —
an always-empty field is a promise, not a feature — and `call_edges` already
says what an entity depends on.

### Every number in the report can be recomputed from the report

A number nobody can check is a number nobody should trust. These are the
recipes, and they were run against seventeen real codebases: every one
reproduces exactly.

**`metrics_by_entity[q].fan_out` and `.fan_in`** count DISTINCT edges of the
entity call graph — the edges of `call_edges` whose caller and callee are both
entities of this report, with duplicates on different lines counted once.

```python
pairs = {(c["caller"], c["callee"]) for c in r["call_edges"]
         if c["caller"] in names and c["callee"] in names}
fan_out = sum(1 for a, _ in pairs if a == q)
```

Counting rows of `call_edges` instead gives a larger number: a call to a
library is an edge and not a graph node, and the same call written on three
lines is three rows and one edge.

**`reachable_from_entry`** is what a walk of those same edges reaches from every
entity carrying an `entry_point`.

**`hotspots[].score`** is `fan_out × 0.35 + cyclomatic_complexity × 0.40 +
depth × 0.25`, and an entity is listed when it reaches `3.00`. **Compute it in
hundredths**: `fan_out × 35 + cyclomatic × 40 + depth × 25 >= 300`. The weights
sum to one and the metrics are counts, so scores land exactly on the threshold —
`fan_out 6, cyclomatic 1, depth 2` is exactly 3.00 — and in binary floating
point that comparison answers differently at 32 and at 64 bits. Integers answer
the same everywhere.

**`metrics_by_entity[q].depth`** is the longest chain of call-graph components
reaching the entity: collapse each cycle to one node, then a component's depth
is one more than the deepest component that calls into it, and zero when
nothing does.

**`fragility.score`** is `dependency × 0.6 + (1 − doc_coverage) × 0.4`, where
`dependency` is `min(avg_fan_out ÷ 20, 1) × 0.7 + min(cycles ÷ files, 1) × 0.3`.
`files` is the size of `file_hashes`, `cycles` is the length of
`dependency_cycles`, and `avg_fan_out` is the number of DISTINCT file-to-file
edges divided by `files` — an edge being a `dependencies` entry that is not
`extends` or `implements` whose `source` and `resolved_target` are two
different files of this report.

**`risk_index.score`** is `complexity × 0.35 + coupling × 0.25 +
documentation × 0.25 + cycles × 0.15`, and every component is published beside
it so the sum can be taken apart:

| Component | How it is derived |
|---|---|
| `complexity` | `min(max ÷ 40, 1) × 0.5 + min(share ÷ 0.05, 1) × 0.5`, where `max` is the highest `cyclomatic_complexity` in `metrics_by_entity` and `share` is the fraction of its entries above 10 |
| `coupling` | `min(avg_fan_out ÷ 4, 1)`, the same `avg_fan_out` as above |
| `cycles` | `min(len(dependency_cycles) ÷ 3, 1)` — a count, not a ratio to file count: one import cycle in a hundred files is one architectural defect, and dividing it by a hundred says it is nothing |
| `documentation` | `1 − doc_coverage` |

**Why a second score rather than a rebalanced one.** Measured across eleven
crates, 88–100 % of `fragility` is its documentation term: the structural half
contributes 0.007 to 0.06 in practice. Its fan-out divisor is 20 for a quantity
that ranges 0.00–3.00, and cyclomatic complexity is not an input at all.
`fragility` is left exactly as it is because it is a published field with
consumers — a score that quietly starts meaning something else is worse than one
that is wrong in a known way.

The divisors above are set from measured ranges, not chosen: complexity peaks at
7–36 across those crates, the share above 10 runs 0–3.3 %, and file-to-file
fan-out 0.00–3.00.

**`production`** repeats `doc_coverage` and `risk_index` over production code:
every entity without `non_production`.

| Field | How it is derived |
|---|---|
| `entities[].non_production` | `path` when the file sits where tests, specs, fixtures, examples, benchmarks or fuzz targets live (`tests/`, `examples/`, `benches/`, `fuzz/`, `*.test.ts`, `*_test.go`, `test_*.py`, `conftest.py`…), `test_attribute` for Rust `#[test]` items and items inside `#[cfg(test)]` modules. Absent means production code |
| `production.entities` | How many entities carry no `non_production` |
| `production.doc_coverage` | The share of those entities whose `documented` is `true`, among those that have a `documented` |
| `production.risk_index` | The `risk_index` recipe above, with two changes: `complexity` reads only the `metrics_by_entity` entries not named by a non-production entity, and `documentation` is `1 − production.doc_coverage`. `coupling` and `cycles` are the whole tree's |

Coupling and cycles stay whole-tree because they are measured between files, and
an import cycle through a test file is still a cycle in the tree. The
whole-tree fields keep their meaning: on muundo itself 62 % of the entities are
tests, which is why both answers are published.

`cyclomatic_complexity` is read from the source, not from the graph, so it is
checked by re-running the analysis rather than by arithmetic — which is what
`muundo verify` does.


### A qualified name says where an entity lives

`entities[].qualified_name` is `<file>::<scope chain>::<name>`, and the scope
chain is what keeps two entities apart: a method carries the type it is
implemented on, a nested function its parent, a C++ member its namespace.

**An `impl` for a reference is its own scope.** `impl Default for &'_
StyledStr` implements `Default` for `&StyledStr`, not for `StyledStr`, and its
method is `styled_str.rs::&StyledStr::default`. Filed under `StyledStr`, it was
what `StyledStr::default()` found — while `StyledStr` derives `Default`, which
is what that call runs.

Two same-name entities can still share a key, and both are honest:

- a function defined twice under `#[cfg(unix)]` and `#[cfg(windows)]` — one
  function, compiled one way or the other;
- an overload, which needs types to tell apart and is the consuming
  application's job (see [Design decisions](DESIGN-DECISIONS.md)). In Rust that
  is two `impl From<A> for X` / `impl From<B> for X` blocks; in C++ and Ada it
  is the ordinary way to write a library, and it is where nearly all of these
  are — 305 entities across a measured corpus, against 21 `#[cfg]` pairs;
- a callable bound to a property of an ANONYMOUS object that repeats inside one
  function. `tenants.list` and `workspaces.list` are two names, and the index
  tells apart the elements of one array, but six separate `nextSteps: [{ action:
  … }]` literals passed to six different calls give their first elements the
  same path. Eleven entities in one real file of 1 941, each a one-line
  callback.


### A closure is an entity

A closure, lambda, arrow or function literal no name is bound to is an
entity of its own, `parent::<closure#N>` after the callable it is written in
(`<lambdaN>` in Python, `<init#N>` for a Kotlin `init {}` block), in Python,
PHP, Java, Kotlin, C#, Go, Rust, C++, JavaScript, TypeScript and ArkTS. The
calls written in it are its own: their `caller` is the closure, not the
function around it, and its complexity is its own and out of its parent's.
Its number is a position, as a route handler's is.

Three keys of `entities[].metadata` say what such an entity is, and one says
what a call site may run:

| key | on | means |
|---|---|---|
| `anonymous` | every closure entity | `true`: no name is bound to it; it is not assessed for documentation |
| `own_this` | a JavaScript or TypeScript function handed to someone, or declared inside a function | `true`: its `this` is its caller's, so no `this.m()` in it is answered |
| `literal_this` | a member of an object literal | `true`: its `this` is the literal, no class |
| `closed_holder` | a PHP function calling what a closed holder hands back | the closures it may run, sorted: PHP-Parser's `ParserAbstract::doParse` lists the 963 `$reduceCallbacks` closures. Reachability, `impact` and a diff follow it; no call edge names them |

### What a declaration records about its own body

Three fields, and they cover different amounts of it:

| Field | What it holds |
|---|---|
| `source_snippet` | The declaration's text, **cut at 500 characters** with `...` |
| `body_features` | Signals extracted from the body: use-def chains, argument flows, loop spans, a few counts |
| `content_digest` | BLAKE3 of the declaration's **exact bytes**, in hex |

**`content_digest` exists because the first two are not enough.** Measured on
`pallets/click`, `dtolnay/anyhow` and `sindresorhus/ky`: an edit deep inside a
long function — past the snippet cap, moving no body feature — left no trace at
all. A diff of the two reports named the FILE and no declaration, and called
itself complete, because the reports genuinely did not differ. 42 % of muundo's
own `core/` declarations are long enough to fall in that hole.

The digest closes it: any edit inside a declaration changes it. And a
declaration that only MOVED keeps it, because bytes are not positions — which
is what lets a diff go on telling a move from a change.

**A declaration's bytes include what is written above it.** `source_snippet`
and `content_digest` cover the declaration as the grammar sees it — a Python
`@decorator`, a Rust attribute, an annotation — while `line_number` names the
`def`/`fn` line itself. So a `@pytest.mark.parametrize` list that gains a case
changes the digest of the test below it, and the recorded span does not move.
That is deliberate (the decorator is part of the declaration) and it is stated
here because the two ranges are not the same range.

### A callee is a name

`call_edges[].callee` and `body_features.argument_flows[].callee` name what is
called. Where resolution succeeded that is a qualified name
(`src/db.ts::connect`, `std::path::PathBuf::from`); where it did not, it is the
name as written (`collect`, `express.Router`).

**`call_edges[].wrote` keeps what the source wrote**, where the callee no
longer says it: `xs[0].append` read as `xs.append`, a chain shortened to its
last call, a name an alias was followed through. Absent where the two are the
same, which is almost every edge. A reader putting an edge back against the
source line needs it: `xs[0].append` calls what `xs[0]` holds, not `xs`.

**`<cut>` stands for text a file could not afford.** Each call of a chain keeps
the whole chain before it, so a chain of `n` calls keeps text that grows with
`n × n`. One file may keep 64 MiB of it (`MUUNDO_MAX_CALL_TEXT_BYTES`); the
largest real file we measured keeps under 1 MiB. A call made after the budget is
spent keeps only its own name, as `<cut>.route` — or `<cut>` alone for `f()()`,
which has none — and is not resolved through what it was called on. The file is
then in `partial_analysis` under `call_text_budget`, so the report says it is
incomplete.

It is never a piece of source. A method chain is an expression, and the part of
it that names the call is the segment after its last top-level separator:
`v.iter().map(…).collect` is a call to `collect`. A type argument is not part of
the name — `collect::<Vec<_>>` and `collect::<HashSet<_>>` are one function.

A closure called on the spot is the closure it writes: `(|| { … })()` in
Rust, `go func() { … }()` and `defer func() { … }()` in Go, `[] { … }()` in
C++ and `(() => …)()` in the JavaScript family call `parent::<closure#N>`,
placed in the tree. A Python `(lambda: …)()` is still called `<closure>`,
and not placed. `<closure>`
invents nothing: it says the one true thing about the callee. Across seventeen
real projects, ONE callee in 118 000 is still not a name, and it is a Python
expression naming two candidates (`(analyzer or _fallback)`).

Everything else that is not a name is removed rather than kept. A type argument
(`decode_as<Json>`), a leading operator word (`await invoke`), a pointer arrow
(`it->is_null`) and a literal receiver (`2_u64.pow`, `/re/i.test`) all named a
call after something that is not the call.

**A dotted name is a module, not a file.** `verify` reads a name shaped
`<head>::<rest>` as a claim about the file `<head>` when `<head>` is a path — it
holds a `/`, or it ends in an extension muundo reads. `importlib.util::find_spec`
and `xml.etree::parse` name modules, so nothing is asked to hash them.

### What became of a call

`call_edges[].resolution` says what became of `callee`, the way an import edge
says what became of its target:

| `resolution` | Meaning |
|---|---|
| `in_tree` | `callee` is the qualified name of an entity in this report |
| `outside` | It leaves the tree: it arrives through an import that names something this analysis does not follow (a package, a standard library, another module path), or its receiver holds a value no class of the tree can be (`placed_by` says which proof — see below) |
| `unresolved` | It arrives through an import that names THIS tree, and nothing here answers to it — a gap in this report |
| `undetermined` | No evidence either way |
| `parameter` | `callee` is a parameter of the function around the call, declared at `declaration_line`; the code that runs is whatever each caller passes |
| `local` | `callee` is a local of the scope around the call, declared at `declaration_line`, holding a value this file does not write as a function: the result of a call that returns a declared type, an element of a loop, a `let` typed with a function type |
| `macro` | `callee` is a C or C++ function-like macro the tree defines, which the preprocessor replaces with its body: `<file>::<name>` with its `#define` at `declaration_line` where the tree defines it once, the name alone where it defines it more than once |

**`undetermined` is the honest majority, and it is the point.** A call to
`unwrap`, `len` or `map` is a method on a receiver whose type this analysis does
not track. Nothing about it says the target is external, so nothing here says
so. Measured across six trees in six languages: `in_tree` **8–19 %**, `outside`
**0–25 %**, `unresolved` **0–21 %**, and `undetermined` the rest. Without this
field all of it was one raw string, so a caller could not tell "muundo declines
to follow this" from "muundo missed this" — and "who calls this function"
quietly inherited the difference.

**`call_edges[].open_reason` says why an `undetermined` call stayed open.**
It is read off what the source writes for the call and what the tree declares,
and it never changes the resolution. Absent on every other edge.

| `open_reason` | The call | Example |
|---|---|---|
| `receiver_type_unknown` | A method on a variable, a parameter or a literal whose type muundo does not know | `res.end()` |
| `return_type_unknown` | A method on what another call returned, whose type is not known | `request(app).get('/')` |
| `field_type_unknown` | A method on a field of `self` or `this` whose type is not known | `self.scope_manager.get_scope()` |
| `implicit_receiver` | A bare name inside a type, in Java, C#, C++ or Kotlin, or in a Kotlin script: it may be a member of a receiver the source does not write | `add(x)` in a Kotlin class |
| `self_member_not_declared` | `self.x()` or `this.x()`, and no class of the caller's line declares `x` | `self.assertEqual(…)` |
| `qualifier_not_declared` | `T.f()` or `T::f()`, and the tree declares no `T` | `Convert.ToInt64(…)` |
| `name_not_declared` | A bare name no declaration in reach of the call answers for | |
| `builtin_shadowed` | A name the language provides that the tree also declares, so the call may be either | `len(x)` beside a `def len` |
| `wildcard_import` | A bare name the file may receive through an import of a whole module | `from m import *`, `import java.util.*`, `using System;`, `use Ada.Text_IO;` |
| `implicit_call` | A call the source does not write | `for x in y` calls `__iter__` |
| `several_candidates` | Several declarations of the tree fit, and nothing written tells them apart | a method of a Rust trait several types implement |
| `computed_name` | The name is computed when the code runs | `obj['m']()`, `$this->$f()` |
| `eval` | Code run from a string | `eval`, `exec`, `new Function`, `__import__` |

Two endings carry the two families: `_unknown` where muundo does not know a
type, `_not_declared` where no file of the tree declares a name. Counting the
reasons over a report says where its open calls come from: across 53 measured
trees, a receiver whose type is not known is 49 % of them, and what another call
returned 17 %.

**A Python call into Rust through PyO3 is `in_tree`.** `from fastmath._core
import add` then `add(1, 2)` runs the `#[pyfunction] fn add` of the tree: the
`bridge_nodes` say which Python names each `#[pymodule]` exposes, and a Python
call that names one — directly, through the module (`_core.add`), as the class
it builds (`Counter()`), or as a method on a name built as `c = Counter()` —
reaches the Rust declaration, placed by `import`. The module must be one the
file imports; a call on what a method returned is not taken for the class.

**`call_edges[].declaration_line` names the overload.** A qualified name is not
an overload id: `JsonConvert.cs::JsonConvert::SerializeObject` is eight
declarations, and an `in_tree` edge naming it names all eight. Where what the
call passes — how many arguments, and the types the source writes for them,
against the types written for each declaration's parameters — fits exactly one
of them, that declaration's `line_number` is here, and `callee` with it is one
declaration. Absent where the name is one declaration, and where more than one
fits: a reader then has the set, never a guess. Nothing is inferred to fill it.
A literal has a type, a construction names one, a plain name has the type its
own declaration wrote, a call has the type the declaration it reached returns,
`this` is the caller's class, `X.class` a `Class`, a lambda a function with no
name. Two class types are judged by the hierarchy this tree WRITES: a declared
type may be passed as its written bases and as a type outside the tree only
where its ancestry leaves the tree, nothing outside the tree extends a type
inside it, and two types the tree does not declare never refuse each other.
Where several overloads fit and every argument's type is known, the most
specific of them is named, as Java and C# name it, and a fixed-arity overload
before a variadic one, as their phases order them; a spread argument (`*args`,
`...args`) reaches only a variadic. In Java, C# and Kotlin the set spans the
written hierarchy — the base's `WriteValue(char?)` over the override's
`WriteValue(object?)` for a `char?` — and the edge's callee moves to the
base's declaration when the base's wins; a `private` or `protected` member
the caller cannot reach is out, as is a C# explicit interface implementation
reached through anything but its interface; a call that writes type arguments
reaches a declaration with as many type parameters. A Rust method a type
derives — `clone`, `default`, `eq`, `cmp`, `hash`, `fmt` — reaches the type. Kotlin's trailing lambda is an argument,
its `vararg` and default values are the parameter's, and a call on a receiver
reaches an extension function through the receiver's type, then the caller's
Gradle source set, with the `expect` half of an `expect`/`actual` pair set
aside. A bare Kotlin call inside a lambda with a receiver —
`buildCodeBlock { add(x) }`, `with(b) { … }`, `x.apply { … }` — asks that
receiver before the class around it, as Kotlin does: a local first, then each
receiver from the innermost outward. A member a Kotlin class delegates to a
standard interface with `by` (`MutableMap<…> by map`) reaches the class, at
its own line, where kotlinc writes the forwarding method. In Go, `s[i].M()`
on a named collection type (`type byName []*Command`) reaches the element's
`M`.

**`--lsp <command>` asks a compiler instead.** A language server — the flag
takes its command, `rust-analyzer` or `clangd` — knows what a name holds, which
overload an argument list picks and what a receiver's type is. On `anyhow`,
against rustc's own debug info, the call sites placed correctly go from 59 to
119 of 120. Three things follow, and none is optional: the server's name and
version join `analyzer_provenance.resolvers` and therefore the snapshot id, so
two toolchains are two analyses; every edge it placed carries `resolved_by`; and
`verify` on a machine without that server answers `resolver_absent` rather than
replaying a weaker analysis and blaming the difference on the tree.

**`--bind-unique-names` asks for a different kind of answer.** Where muundo
cannot prove what a name holds, `x.m()` has no evidence of where it lands and
stays `undetermined`. Where the tree declares that name EXACTLY ONCE there is nothing
to choose between, and this flag binds it. It is OFF by default and it is
recorded in the report's configuration, because it changes what `in_tree`
MEANS: every other in-tree edge is proved by something the source writes, and
one bound this way is proved by the absence of an alternative — which a file
added tomorrow can remove without touching either end.

What it costs, measured against a compiler on caller→callee pairs:

| | found, off | found, on | contradicted, off | contradicted, on |
|---|---|---|---|---|
| gson, against javac | 3 600 | 3 936 | 80 | 401 |
| clap_builder, against rustc | 610 | 1 130 | 28 | 336 |

On Rust it nearly doubles what is found and the compiler contradicts about one
of every two it adds; on Java it adds one right answer for every wrong one.
Whether that is a good trade depends entirely on what the report is for, which
is why it is a flag and not a rule.

Two settings go with `--lsp`. `--lsp-budget <N>` caps how many calls are asked
about (default 2000), and `--lsp-start-timeout <SECONDS>` how long to wait for
the server to open the project (default 180). It is one deadline for the whole
start: the answer to `initialize` and the wait for the server to go quiet once
it has the project. A server still busy when it runs out is recorded as
`unavailable`, and the analysis goes on without it. The setting matters on a
real project: a server reads a BUILD, and OmniSharp restores NuGet packages
before it answers anything. Where a server cannot be started, the provenance
says so — `unavailable: <the server's own words>` — and not one edge changes.

The command is the whole configuration, arguments included, because that is
how a server is told where the project is:
`--lsp "ada_language_server --config als.json"`,
`--lsp "OmniSharp -lsp -s Src/Thing.sln"`,
`--lsp "jdtls -data /tmp/ws"`.

**What the server did is one line in `analyzer_provenance.resolvers`**, keyed by
the command as given and written `<identity> (N placed, M confirmed)`: the
server's name and version, how many calls its answer changed, and how many it
only agreed with. When `--lsp-budget` ran out before every call was asked, the
note ends `, budget reached)` — `<identity> (N placed, M confirmed, budget
reached)` — and the calls it did not get to are left as they were, never
guessed at. A server that could not start is recorded as `unavailable: <why>`
instead.

**The calls nothing placed are asked first.** The pass asks about every call not
already `in_tree`, the `undetermined` and `unresolved` ones before the `outside`
ones, each group in report order. An `outside` call already carries this
analysis's own evidence, so the server can only confirm it; asked in report
order, the C of the Modelica Standard Library spent the whole budget on 2 629
such calls and never reached one of its 62 `undetermined`.

**`placed` counts only what an answer changed.** An answer that leaves a call's
resolution and callee as they were is a confirmation: the edge names the server
in `resolved_by`, and the count says `confirmed`, not `placed`. "1 024 placed"
on that same tree had changed nothing.

**`--python-env <dir>` and `--typescript-lib <dir>` read what a library
declares.** A call on a value a library made can only be judged from the
library: `session.info.get(…)` reaches nothing of the project where
SQLAlchemy declares `info` a `Dict`, and may reach the project's own object
where a library declares `Any`, as click does for `ctx.obj`. `--python-env`
takes a virtualenv's root (`--python-env .venv`) and reads, for every module
the project imports, the classes it imports from it — their annotated
attributes and properties, from a `.pyi` stub where one is installed — and
the return types of the module's functions; the standard library from the
typeshed stubs mypy installs in that environment. `--typescript-lib` takes a
TypeScript install's `lib` directory (`node_modules/typescript/lib`) and
reads what the platform declares: `Response.headers` is a `Headers`. Neither
adds a node to the graph: the libraries' types answer questions about the
project's calls and nothing else. A library type never makes a call
`in_tree`, and `Any`, a type variable or a union keeps the answer open.
Both are off by default, because they read outside the analysed tree. What
was read joins `analyzer_provenance.resolvers` as `library-types`, package by
package with its version — `python:sqlalchemy=2.0.51, typescript:lib=5.8.3` —
and with it the snapshot id; `verify` answers `resolver_absent` for such a
report, as for a language server.

**How far to trust each value** is not a matter of taste: an edge called
`in_tree` is right 1.000 of the time against clang on C, 0.944 against rustc on
Rust and 0.820 against clang on C++, and of the calls it does not place it says
so rather than misplacing them 0.86 to 0.98 of the time. See
[What has been measured](MEASUREMENTS.md).

### How a call was placed

`call_edges[].placed_by` names the FAMILY of rule that gave the edge its
resolution, so a reader who needs certainty can keep the families measured at
1.000 and treat the rest as leads. Each family's precision, against each
language's own compiler, is in [What has been measured](MEASUREMENTS.md).

| `placed_by` | The evidence |
|---|---|
| `callers_file` | A declaration in the caller's own file |
| `local_scope` | A scope the callee writes, resolved inside this file |
| `import` | An import, a `with`, a `using`, a module binding the file writes |
| `package` | A namespace or package path the call writes out |
| `self_receiver` | `self`, `this`, or a named enclosing instance |
| `inheritance` | A base class, an implemented interface, a supertype |
| `written_type` | The type the source writes for the receiver: an annotation, a declaration, a literal (`[]`, `{}`, `"s"`) |
| `return_type` | What the call that made the receiver returns: a declared return type, or a function of the standard library whose result Python fixes (`str.split`, `re.finditer`, `Path.rglob`, `json.loads` without a keyword) |
| `visible_unique` | The only declaration of that name the caller can see |
| `unique_name` | The only declaration of that name in the tree; only with `--bind-unique-names` |
| `bare_name` | An Ada bare name judged to be a call rather than a variable read |
| `nothing_declares_it` | Nothing in the tree declares the name, nor the receiver it is written on — the claim measured wrong most often |
| `argument` | The function every caller passes for this parameter |
| `parameter` | The name is a parameter nothing in this file fills; the resolution is `parameter` |
| `local` | The name is a local holding a value no declaration here names; the resolution is `local` |
| `linked` | The one entity of the tree exported under the symbol the call names, both declared by a [language module](#languages-defined-in-another-crate) — a linker's answer |

**`outside` from a value's type, in Python.** A call leaves the tree when its
receiver holds an object of a type no class of the tree can be: a built-in
type (a literal, what `list(…)` or `sorted(…)` makes, a parameter annotated
`list[str]` where the file does not rebind `list`), a compiled `re` pattern or
match, or a `pathlib` path, a `logging` logger and a `str`-annotated parameter
where nothing in the tree could stand in for them. Each refusal is as
deliberate as each answer: an unannotated parameter, an element of a list held
by a name, `json.loads(…, object_hook=…)` and `str(…)` stay `undetermined`,
because each may hand back an object of the tree. A written type that may hold
anything proves nothing either: `any`, `unknown`, `object` and the utility
types (`Partial<…>`, `Record<…>`, …) in TypeScript, `Any` and `object` in
Python, `dynamic` in C#. `Optional[X]` and `X | None` are read as `X`.

**`outside` for a name the language answers for.** A bare call to a name on
its language's list is `outside`, placed `nothing_declares_it`, where the tree
declares no such name: Python's built-ins and exceptions, Rust's prelude, Go's
predeclared functions and conversions, Kotlin's default imports (not in a
`.kts` script), a JavaScript test runner's globals (`describe`, `it`,
`expect`, …), ArkUI's resources, decorators and components, and C#'s
`nameof`, `typeof` and `sizeof`. The lists are files in `core/data/builtins/`,
each naming its source and version; a report answers by the lists of the
build that produced it. In Java, a bare call is `outside` where no method or
function of the tree has its name, and `new T()` where the tree declares no
`T`. In C#, `T.m()` is `outside` where nothing of the tree — a type, a field, a
property, a part of a namespace — is named `T`. In Python, `self.m()` is `outside` where the class climbs to a base the
tree declares nothing of — `unittest.TestCase` — and nothing in the tree is
named `m`, sets attributes by a computed name, or declares `__getattr__` on the
way.

**`in_tree` is exactly the edge set the numbers rest on.** Fan-in, fan-out,
depth and every hotspot score are computed over the call graph filtered to
edges whose callee names an entity of this report — the same membership as this
field, decided in one place so the two can never disagree.

### What became of an import

An import edge carries what the source wrote (`target`) and what this analysis
made of it:

| `resolution` | Meaning | `resolved_target` |
|---|---|---|
| `in_tree` | It names a file in this analysis | that file |
| `unresolved` | It names THIS tree — a relative path, a `crate::` route, an alias the project's own `tsconfig.json` claims — and nothing here answers to it | absent |
| `outside` | It names something this analysis does not follow: a package, a standard library, another module path | absent |

`outside` is a refusal by design (see
[Design decisions](DESIGN-DECISIONS.md)); `unresolved` is a gap in the report.

`resolved_target` is a file this report claims about, so `verify` covers it:
a report naming a file its manifest does not carry is refused as unverifiable.

**`metadata`** is an optional object containing extractor-supplied evidence
about the dependency as written, for example named import members and their
aliases. It is not a resolution claim and the resolver does not reconstruct
it. It is bounded and round-tripped like entity metadata, and the complete
report verification compares it. If no evidence was recorded the field is
omitted from JSON (the native Python getter returns an empty dictionary).
Older reports without it remain readable; a strict reader built before the
field was added may reject reports containing nonempty dependency metadata.
A report diff lists metadata-only changes under `dependencies.metadata_changed`
when an edge identity is unchanged, rather than inventing a structural edge
addition or removal. The original reports retain the exact values.

**`line`** is the line (1-based) of `source` the statement that wrote the import
starts on — `import`, `from … import`, `require(…)`, `use`, `#include`, `with`,
`using` — in every language that reports imports: Python, JavaScript,
TypeScript, ArkTS, Rust, Go, Java, Kotlin, C#, C, C++, Ada and PHP. A statement
over several lines (`use a::{b, c};` written across lines, a parenthesised
`from m import (…)`) gives the line it starts on, for each edge it writes. An
edge no statement wrote — `extends`, `implements`, a state-flow or a bridge
edge — carries no `line`, nor does an import in a report from a build before
the field. It is display, not a claim: `verify` reads nothing from it.

An import of a whole package — Java's and Kotlin's `import com.lib.store.*`
— names a directory and no file. When exactly one directory of the tree is
that package, the edge is `in_tree` and `resolved_target` is its first file in
path order, the package's stand-in.

A Kotlin file is named after nothing in particular: `import lib.helper` names
`fun helper` in whichever file of package `lib` declares it at its top level.
When exactly one does, the edge is `in_tree` and points at that file; two
files declaring the name leave it `unresolved`.

A C or C++ `#include` is read where the preprocessor reads a quoted include
first: beside the file that includes it. `#include "lib.h"` from `src/main.c`
is `src/lib.h` when the tree has it. Nothing else is tried — a header found
through an include path (`-I`) depends on a build this analysis does not
read, and a same-named file elsewhere in the tree is a coincidence — so such
an include stays `outside`.

Edges that are not imports (`extends`, `implements`, the FFI and state-flow
edges) carry no `resolution`. An `extends` edge's `target` is the base's name as
the language looks it up: unqualified in Java (`BookStore` for
`extends com.lib.store.BookStore`), as written elsewhere.

### The configuration that decided how imports resolve

`config_inputs` lists every `tsconfig.json`, `jsconfig.json` and inherited
(`extends`) file the analysis read and used, every Go `go.mod`, every
`package.json` whose `main` a `require` of its directory followed and every
Composer `composer.json`, each with the BLAKE3 digest of the bytes it read
and a `kind` of `ts_config`, `js_config`, `extended`, `go_mod`, `package_json`
or `composer_json`. Paths are relative to the
analysed root, exactly like a `file_hashes` key.

**A `go.mod` says which imports are this tree.** Its `module` line —
`module example.com/depot` — is what makes `example.com/depot/service/store`
the directory `service/store` of this tree rather than somebody else's
package. Each directory of Go source is governed by the nearest `go.mod` above
it, within the analysed root, as Go decides it; an import under that module
path is `in_tree`, pointing at the first Go file of the package's directory in
path order, and a call through it (`store.Count()`) is looked for in every file
of the package. An import under the module path that names no directory with
Go source is `unresolved`, never `outside`. `module_selections` records the
walk for each directory of Go source exactly as `config_selections` records
the `tsconfig.json` one — the places examined and found empty, and the
`go.mod` that decided — so a `go.mod` added below, or the record of a
directory deleted, fails `verify`. It is left out of a report that read no Go.
A `go.mod` above the analysed root is not read: analyse from the module's
root.

**A `composer.json` says which file holds a PHP class.** Under `"autoload":
{"psr-4": {"Ramsey\\Uuid\\": "src/"}}`, `Ramsey\Uuid\Uuid` is
`src/Uuid.php`. Each directory of PHP source is governed by the nearest
`composer.json` above it, within the analysed root; its `autoload` and
`autoload-dev` PSR-4 prefixes are tried longest first, each directory of a
prefix in the order written, as Composer's autoloader tries them. A class a
prefix claims and no file holds where the map says is `unresolved`, and
looked for nowhere else; a class no prefix claims, or PHP with no
`composer.json`, is found by the end of its namespace. `composer_selections`
records the walk as `module_selections` does for `go.mod`, and is left out of a
report that read no PHP.

**It is there because a config decides what the code means.** `tsconfig.json`
says that `@app/db` is `src/lib/db.ts`. Repoint that alias and every call edge
and dependency that crossed it is different — while every source file is byte
for byte identical. `verify` re-reads the configuration too, and a changed alias fails
verification naming the config.

**`verify` reproduces the report; it does not only re-hash it.** After checking
the hashes, it rebuilds the analysis options from the report's recorded
configuration (clamped to the `MUUNDO_MAX_VERIFY_*` ceilings, so an untrusted
report cannot demand more work than the operator allows), re-runs the analysis
from the root, and compares **every source-derived field** — entities,
dependencies, call edges, metrics, scores, hotspots, snippets, the file set —
against the report, excluding only the fields NOT derived from the source
content: the extraction timestamps, the analysed root's own name, and the tool
provenance. This is what a hash cannot see: a metric, score or snippet edited
while its file's bytes were left alone, or a source file **added** since the
report (never in the manifest, so never hashed). Any of them makes the fresh
analysis diverge, and the verdict carries the divergent fields and is
`verified: false`. (When re-reading already found a mismatch, a missing file or a
read error, the verdict is already `false`, so the re-analysis is skipped — it
could only confirm it. The verdict then says `not_attempted`, because a check
that did not run is not a check that passed; see
[What a `verify` verdict says](#what-a-verify-verdict-says).) A report that records no configuration cannot be
reproduced and is refused as `invalid_report` — **including an empty one**: "I
found nothing" cannot be checked against the current root without the options
that produced it, so a provenance-free empty report never verifies against a tree
full of code. The rebuilt options are strict: an unknown analysis `plan` (not
`full` or `fragility`) or an unknown TypeScript state-flow strategy is refused as
`invalid_report` rather than silently normalised into a different analysis, and
the recorded `cross_filesystem` setting is carried over so a report that
descended through a nested mount is reproduced the same way. Reproduction needs
the same engine build; verify with the version that produced the report.

**Hashing what was read is only half of it.** The config that decides is the
NEAREST one above the importing file, so a `tsconfig.json` that did not exist
when the report was made and does now re-points every alias under its directory
— while every file and every config the report listed is byte for byte what it
was. `config_selections` carries the other half: one record per directory of
TypeScript/JavaScript source, with

| Field | What it says |
|---|---|
| `context` | The directory, relative to the analysed root (`""` is the root) |
| `candidates` | The paths examined that held NO directory entry, in the order the walk asks: `<dir>/tsconfig.json`, `<dir>/jsconfig.json`, then the same two in each parent |
| `selected` | The configuration that governs it, absent when none does |
| `decided_outside_root` | The decision was made above the analysed root — this report cannot name it and `verify` cannot check it |

`verify` checks that the empty places are still empty and that the chosen file
still hashes to what the report says. Only then is "the same configs would be
selected again" a fact rather than an assumption.

**A decision made outside the analysed root cannot be verified from it.** That
happens when the containment boundary is wider than the root — which is what the
HTTP server does: the walk finds the governing `tsconfig.json` above the root,
and the report cannot name it. Such a report (`decided_outside_root: true`)
**never receives a successful `verify` verdict**: nothing under `--root` says
whether that configuration still resolves imports the way it did, so `verify`
refuses it as unverifiable (`invalid_report`) rather than answering a narrower
question than the one asked. Analyse and verify from a root that contains the
configuration.

**And it does not take the records on trust.** A document that simply dropped
them would otherwise verify again on exactly the tree they exist to catch. So
`verify` derives which directories must have a record — from the source the
report itself lists — and re-derives each candidate chain from the walk rule. A
record that was deleted, or emptied, is refused as unverifiable (`verify` exits
`2`, `reason: invalid_report`), not answered with a quieter success.

A place that held an unusable config is not an absence: the entry exists, so
recording it as empty would fail a tree nobody touched the day the link's target
appears. Those are named in `partial_analysis` instead, and a report carrying
one is already not complete.

**A config above the analysed root is used and not listed.** Resolution walks
upward from a source file, and where the containment boundary is wider than the
root — which is what the HTTP server does, authorising a request against a
workspace base — it can find a config outside the tree being analysed. That file
has no name relative to the root, so listing it would mean publishing an
absolute path on the analysing machine: unverifiable anywhere else, and a
disclosure besides. Instead the report raises a `config_outside_root` note in
`partial_analysis`, which makes `is_complete` false. Analyse from a root that
contains the config to close it.

A config that was **refused** — oversized, over the shared byte budget, or
unparseable — is not an input either: it decided nothing. Those are named in
`partial_analysis` under `config_read` and `config_parse`.

### Why a file was skipped

Every entry in `skipped_files` carries a `reason` for a person and a
`reason_code` for a program. The sentence may be reworded at any time; the code
is stable and is what to branch on. It is also path-free by design: a skip
reason names no file and no boundary, because a report — and an HTTP error built
from one — travels further than the machine that produced it.

| `reason_code` | What happened |
|---|---|
| `containment_escape` | The path resolved outside the containment boundary |
| `containment_swap` | The file opened was not the in-tree file it was admitted as |
| `containment_open_refused` | The open was refused under containment (a final-component symlink, or the open failed) |
| `unresolvable_path` | The path could not be resolved — a symlink with no target, or an unreadable component |
| `not_a_regular_file` | A directory, FIFO, device or socket wearing a source file's name |
| `unnamable_path` | The path has no spelling a report can carry (not UTF-8, or containing `::`) |
| `outside_analysis_root` | Inside the boundary, outside the analysed tree — a link out of the requested directory |
| `file_too_large` | Over `max_file_size` |
| `unreadable` | Metadata or content could not be read |
| `duplicate_alias` | A second name for a file already analysed under its real path |
| `discovery_error` | The directory walk failed here, so part of the tree was never enumerated |
| `mount_boundary` | Discovery stopped: the directory is on a different filesystem |
| `parse_error` | The file was read but could not be decoded or parsed |
| `nested_too_deep` | The file parsed, but its code nests more than 10 000 levels deep — code inside a Rust macro included |

The first three are the ones a server treats as a security event: the HTTP
surface answers `422` and puts the same code in the error envelope's `reason`.
Everything else is ordinary partiality and comes back with the report.

### Completeness

**A report is complete only when `skipped_files` and `partial_analysis` are
both empty.**

They are not the same thing and neither implies the other. A file muundo could
not decode is in `skipped_files` and contributes nothing anywhere — not an
entity, not a call edge, not a hash — while `partial_analysis` stays empty and
the report looks whole. A tree where every file parsed but the state-flow stage
hit its cap is the other way round.

Either one non-empty means every count in the report is a count over a subset,
and nothing else in the report says which subset. Read `is_complete` before you
quote a number:

```python
if not report.is_complete:
    print("not read:", report.skipped_files)
    print("stopped early:", report.partial_analysis)
```

In Rust it is `report.is_complete()`. In JSON, and in every view cut from a
report, it is `completeness`:

```json
"completeness": {
  "state": "incomplete",
  "skipped_files": { "file_too_large": 2, "parse_error": 1 },
  "partial_analysis": { "parse_recovery": 3 }
}
```

`state` is `complete` or `incomplete`. A skipped file is counted under its
`reason_code` (`unclassified` when it carries none), a stage under its `stage`.

Two codes come from code built to be slow rather than from a broken file. A
file whose syntax tree nests more than 10 000 levels is skipped as
`nested_too_deep`: the deepest real file we measured nests 206. A Rust
macro's arguments are measured too, once read as code. A file whose
calls reached `max_call_text_bytes` is read, and named in `partial_analysis`
under `call_text_budget` — see [A callee is a name](#a-callee-is-a-name). Both
limits count bytes and levels, never seconds, so the same tree gives the same
report on a slow machine and a fast one, and `verify` can reproduce it.

**Every stage a note can name.** `partial_analysis[].stage` is one of these;
`file` names the one file a note is about, where it is about one.

| `stage` | `file` | It appears when |
|---|---|---|
| `file_discovery` | no | The walk met an error (the paths it could name are in `skipped_files`), or stopped at a mount boundary: a subtree on another filesystem was not entered |
| `parse_recovery` | yes | The parser recovered from syntax errors in a file, and the code under them was not read. Counts the errors and the missing tokens, and names the first line |
| `call_text_budget` | yes | A file's calls reached `max_call_text_bytes`; the ones after it kept only their own name |
| `config_parse` | no | A `tsconfig.json` / `jsconfig.json` could not be used, and import resolution ran without it |
| `config_read` | no | Such a file was skipped for size, for the cumulative config-byte budget or by cancellation |
| `config_outside_root` | no | A configuration that decided how imports resolved sits outside the analysed root: the report cannot name it and `verify` cannot check it |
| `state_flow_pairs` | no | One state key had more inject×extract pairs than `MUUNDO_MAX_STATE_FLOW_PAIRS_PER_KEY`; the weakest evidence was dropped first |
| `doc_coverage` | no | Entities were extracted and none could be assessed for documentation, so the coverage term of `fragility` means nothing for this run |
| `path_relativisation` | no | Two entries of a map came to name the same path once made relative to the root; the later one keeps its absolute key rather than replace the first |
A complete report carries `{"state": "complete"}` and nothing else. A CI gate
reads one field and branches on a code:

```sh
muundo analyze --root . > report.json
jq -e '.data.completeness.state == "complete"' report.json
```

**The summary is derived, and checked.** It says what the two lists say and
nothing more, and `verify` refuses a report whose summary disagrees with them
(`invalid_report`) before reading anything else. A report reading `complete`
over a skipped file is the one lie a gate would believe without looking.

**"Unable to answer" is not a state of a report.** An analysis that could not
answer returns no report: the envelope says `"ok": false` with a `reason`, and
the command exits `3` (see [Exit codes](#exit-codes)). Three outcomes, three
signals: `complete`, `incomplete` with counts, or a refusal with a code.

Every report carries the field: 0.1.0, the first schema published, has it.

### Boundary contracts: routes and tables

`analyze --boundary-contracts` fills `boundary_contracts`: the names a file
agrees on with something outside the code — the route both ends of an HTTP
wire write, the table a schema and its queries write. They are what survives
a rewrite in another language when class and method names do not, which is
what a comparison of two ports pairs on.

```json
"boundary_contracts": [
  { "kind": "http_route", "method": "GET", "value": "accounts/{}",
    "file_path": "src/main/kotlin/AccountController.kt", "line_number": 12 },
  { "kind": "database_table", "method": null, "value": "audit_log",
    "file_path": "src/main/java/Audit.java", "line_number": 40 }
]
```

**Opt-in, and the report says whether it was asked.** Without the flag the
array is empty, and an empty array alone cannot tell "this code names no
route" from "nobody asked". `analyzer_provenance.configuration.boundary_contracts`
says which: `true` when they were collected. `verify` replays the analysis with
the same setting. In a view the family is `contracts`; an
[architecture](#an-architecture-what-is-forbidden-or-required-and-whether-the-code-does-it)
reads them as its `table` and `route` relationships. In Rust the option is
`AnalyzeOptions::extract_boundary_contracts`.

| Field | What it holds |
|---|---|
| `kind` | `http_route` or `database_table`. Match on it and skip a kind you do not know: it is the one field built to grow (a queue, a preference key) |
| `method` | For `http_route`, the HTTP method in capitals — `GET`, `POST`, `PUT`, `DELETE`, `PATCH`, `HEAD`, `OPTIONS` — or `null` when the call names none (`fetch(…)`, `request(…)`): unknown, not guessed. Always `null` for `database_table` |
| `value` | For `http_route`, the route normalised as below. For `database_table`, the table name in lower case |
| `file_path` | The file, relative to the root, `/`-separated — the same spelling as `entities[].file_path` |
| `line_number` | 1-based line of the string literal that states it (for a table named by an argument, the line of the argument list) |

One row per place: the same route or table written on two lines is two rows,
and a row is unique by `kind`, `value`, `method` and line within its file.
Within a file, rows are ordered by `value`, then line.

**`http_route` — only with a verb.** A string literal is a route only when the
call or annotation that introduces it names an HTTP method: the last word
before the literal, at most four syntax levels up, one of `get`, `post`,
`put`, `delete`, `patch`, `head`, `options` (the `method`), or `request`,
`fetch` (`method` `null`). Case does not matter — `@GET`, `@Get`, `.get`,
`r.GET` — but the word must stand alone: `getColumnIndex(` and `doPost(` name
no verb. Never from the literal's shape alone, so a row is a fact and not a
guess; the price is the routes listed below as not seen.

- Under an annotation, a decorator or an attribute the literal is taken as
  written: Retrofit `@GET("users")`, Micronaut `@Get("/accounts/{id}")`,
  FastAPI `@app.get("/items/{id}")`, Rocket and actix `#[get("/x/<id>")]`.
- After a method call it must also look like a path — a `/`, a `{` or a `<`
  in it, or a leading `:` — so `map.get("count")` is not a route: Express
  `app.get('/users/:id')`, gin `r.GET("/x/:id")`, chi `r.Get("/x")`, Ktor
  `get("/health") { }`, Laravel `Route::get('/x/{id}')`, axios
  `client.get<Page>('/pages')`, `fetch('https://host/v2/search?q=1')`.

The `value` is the route as both ends would have to write it:

| Written | `value` |
|---|---|
| `/accounts/{id}`, `accounts/:id`, `` `/accounts/${id}` ``, `/accounts/<id>` | `accounts/{}` |
| `https://api.example.com/v2/search?q=1#top` | `v2/search` |
| `/Users/` | `Users` |

Scheme, host, query and fragment are dropped, and empty segments with them,
so leading, trailing and doubled `/` disappear. Every placeholder — `{id}`,
`${id}`, `:id`, `<id>` — becomes `{}`, because its name is not part of the
contract. A literal segment keeps its case: a URL path is case-sensitive.
The whole literal is not a route when a segment holds anything but letters,
digits and `-` `_` `.` `~`, or is longer than 64 characters; when the literal
is longer than 200; when it is a URL with no path; when it starts like a local
path (`./`, `../`, `/usr/`, `/etc/`, `/tmp/`, `/var/`, `/home/`, `/opt/`,
`/data/data/`, `c:/`); or when it ends like a file (`.kt`, `.java`, `.ts`,
`.json`, `.png`, `.yaml`, …).

**`database_table` — from what declares or queries one.** Four sources, each
lowercased:

- **A SQL statement in a string literal**, keyword in capitals and
  corroborated by the rest of the statement: `CREATE TABLE [IF NOT EXISTS] t`;
  `INSERT INTO t` with `VALUES`; `DELETE FROM t` with `WHERE`; `UPDATE t` with
  `SET`; `FROM t` and `JOIN t` with `SELECT`. The table is the identifier that
  follows — two characters at least, starting with a letter, not a SQL word.
  Lower-case SQL is not read: prose in a log message is full of `from` and
  `update`.
- **An entity declaration:** Room `@Entity(tableName = "carts")`, an ORM's
  `@Table({ name: "carts" })` — an `@Entity` or `@Table` annotation whose
  argument names the table.
- **A constant whose own name says it holds a table** — ending in `_TABLE` or
  `_TABLE_NAME`, or starting with `TABLE_` — bound to a string literal:
  `static final String ORDERS_TABLE = "orders"`,
  `const BOOKMARKS_TABLE = "bookmarks"`. It is a declaration, used or not.
- **A table passed by name:** the first argument of `RdbPredicates(…)`,
  `predicates(…)`, `querySql(…)` or `table(…)`, or any first argument whose
  name says it is a table (`DbTableConst.BOOKMARKS_TABLE`).

A name written through a constant — `FROM ${USERS_TABLE}`, `RdbPredicates(T)`
— is resolved against the file's own string constants, then against every
file's: a qualified name (`DbTableConst.X`) first, a bare name only when one
value answers to it. A name still unresolved, or ambiguous, is dropped, never
published half-read.

**What is not seen**, so that an absence is read as one:

- A route built by concatenation (`base + "/users"`) or held in a variable.
- A verb the list does not name: Spring `@GetMapping` and `@RequestMapping`,
  ASP.NET `[HttpGet]`, `[Route]` and `MapGet`, Flask `@app.route`, Go
  `http.HandleFunc`, JAX-RS `@Path` (read only when written straight after
  its verb, `@GET @Path("/x")`), `GetAsync`.
- A class-level prefix — `@Controller("/accounts")`, `@RequestMapping("/api")`,
  `@Path` — is not joined to the method's route, on any side: two ports are
  compared like with like, and a prefix that differs between them is not seen.
- Which end serves a route and which calls it: a row says the file names it.
- A table named only in lower-case SQL, in SQL assembled by concatenation
  (`"SELECT * FROM " + T`), or by an ORM call that names no table in a string.
- A table constant read only where the grammar gives a binding a `name` and a
  `value`: Java, JavaScript, TypeScript and ArkTS. A Kotlin `const val`, a
  Python, Go, Rust or C# constant is not read, so neither is a table named
  through one.

## Python

```python
import muundo

analyzer = muundo.MuundoAnalyzer(root, languages)
report = analyzer.analyze()
```

The parse runs once per analyzer and is cached for its lifetime; the options
are fixed at construction, so a fresh analysis means a new analyzer.

**Between analyzers, the same cache as the command line.** By default
(`cache=True`) a new analyzer reads back what each unchanged file says about
itself and what each call was resolved to ([the parse
cache](#the-parse-cache-only-the-files-that-changed-are-read-again)), and a
full report whose every input is unchanged is
[given again](#a-report-served-again-only-where-nothing-moved) rather than
analysed. On a tree of 1,794 files that is about 1 s for an unchanged tree and
3 s after a one-file edit, where analysing from nothing takes 25 to 30 s; the
report is the same, but for the time it was made. `MuundoAnalyzer(root,
languages, cache=False)` analyses from nothing.

What the engine answers about a report is reached the same way, by the same
functions the command line, the HTTP server and MCP call. A report is an
`AnalysisReport` or the JSON of one (`report.to_json()`, `load_report(text)`);
every answer is a `dict`, the JSON the command line prints:

```python
muundo.verify(report, "/path/to/tree")                      # {"verified": True, …}
muundo.diff(before, after, depth=1, declaration=text, format="toml", max_bytes=20000)
muundo.check_architecture(report, text, "toml", draw="mermaid")
```

A verdict is an answer — `verified: False`, `verdict: "violated"` — never an
exception. `MuundoError` means nothing was answered, and its message ends with
the code in parentheses (`(invalid_report)`, `(invalid_declaration)`,
`(not_drawable)`, `(answer_too_large)`); a bad argument (`format="docx"`) is a `ValueError`.
`report.module_selections` is the `go.mod` each directory of Go source was
governed by, beside `config_selections`, and `report.composer_selections` the
`composer.json` each directory of PHP source was.
`report.provenance` holds `muundo_version`, `tree_sitter_version`,
`grammar_versions`, `analyzed_at`, `configuration` and `program` — a
`ProgramIdentity` (`name`, `version`, `details`) for a report made by a
[program built on muundo](#which-parser-produced-it), `None` for every other,
this module's own included.

## CLI — `muundo`

The command is `muundo`. It is built by the `muundo-cli` crate, which is a
packaging name and not something you type.

Every subcommand writes one JSON object — `{"ok": true, "data": …}`, or an
error — except `query --format text`, which writes plain text for a person to
read (see [Asking a snapshot one question](#asking-a-snapshot-one-question)).

| Subcommand | What it does |
|---|---|
| `analyze` | Full analysis of a tree |
| `view` | See the code graph in a browser, level by level — see [`muundo view`](#muundo-view) |
| `metrics` | Metrics for one named entity |
| `fragility` | Fragility score for a tree. The FAST plan: it skips cyclomatic metrics, so `risk_index` is absent — use `analyze` for that |
| `hotspots` | The riskiest entities, most first |
| `verify` | Re-run the analysis and check that a report reproduces — its source hashes, the configuration that resolved imports, AND every source-derived field |
| `diff` | Compare two reports: what changed, and what to look at again |
| `architecture` | Check a report against a declared architecture: what is forbidden or required, and whether the code does it; draw both |
| `snapshot` | Keep an analysis between two questions: `save`, `list`, `show`, `ref`, `prune` |
| `query` | Ask a stored snapshot one question, without reading the report: `search`, `entity`, `callers`, `callees`, `impact`, `file`, `files`, `summary`, `freshness` |
| `install`, `uninstall` | Tell an agent muundo is here — Claude Code or Codex — and take it back; see [An agent](#an-agent-told-once-where-it-reads) |
| `info` | Version, accepted language names, and host information |

Global options:

| Option | Meaning |
|---|---|
| `-v`, `-vv`, `-vvv` | Verbosity: info, debug, trace |
| `--input FILE` | Read the JSON request from a file instead of the flags |
| `--no-parse-cache` | Parse every file again instead of reading back what an earlier analysis of the same bytes produced — see [The parse cache](#the-parse-cache-only-the-files-that-changed-are-read-again) |

Per subcommand:

| Subcommand | Options |
|---|---|
| `analyze` | `--root` (default `.`), `--languages` (comma-separated), `--output json\|pretty\|compact\|compact-json` (`json` and `pretty` are the same pretty-printed JSON, the default; `compact` and `compact-json` are the same single line; case is ignored, any other value is refused), `--graph` ([a graph beside the report](#graph-a-graph-beside-the-report)), `--ts-stateflow-strategy`, `--boundary-contracts` (also report [routes and tables](#boundary-contracts-routes-and-tables)), `--bind-unique-names` (bind `x.m()` to the only declaration named `m`), `--lsp <COMMAND>` (ask a language server about the calls nothing placed), `--lsp-budget <N>` (default `2000`), `--lsp-start-timeout <SECONDS>` (default `180`), `--python-env <DIR>` (a virtualenv's root: read the types its libraries declare), `--typescript-lib <DIR>` (a TypeScript install's `lib` directory), `--fail-on-incomplete` (exit `4` when code was left out), `--fields` (answer with a [view](#a-view-a-bounded-answer-that-says-what-it-left-out)), `--max-items`, `--max-bytes`, `--no-report-reuse` (analyse even when [nothing moved](#a-report-served-again-only-where-nothing-moved)) |
| `view` | `--root` (default `.`), `--languages` (comma-separated), `--out <FILE>` |
| `metrics` | `--root` (default `.`), `--entity` |
| `fragility` | `--root` (default `.`) |
| `hotspots` | `--root` (default `.`), `--top-n` (default `10`) |
| `diff` | `--before`, `--after` (a file, `-`, or `@<id-or-name>`; both `-` reads the two reports from standard input, the earlier first), `--depth` (default `1`), `--max-items`, `--max-bytes`, `--declared` and `--format` (what the change does to a declared architecture), `--store` |
| `architecture` | `--report` (a file, `-`, or `@<id-or-name>`), `--declared` (the declaration), `--format` (when its extension does not say), `--max-items` (evidence listed per rule, default `20`; the totals are always given), `--draw` (a `.mmd`, `.puml`, `.dsl` or `.md` file to draw both into), `--store` |
| `snapshot save` | `--root`, `--report`, `--languages`, `--label`, `--revision`, `--ref`, `--store` |
| `snapshot list` / `show` / `ref` / `prune` | `--store`; `prune` takes `--keep` (default `5`) and `--max-age-days` |
| `query …` | `--snapshot` (default `head`) or `--current DIR`, `--excerpts`, `--format json\|text`, `--max-bytes`, `--store`; `search` takes words, `--max-items` and `--offset`; `callers`/`callees`/`impact` take `--depth` (default `1`), `--max-items` and `--offset`; `file` takes `--max-items` and `--offset`; `files` takes `--under PREFIX`, `--max-items` and `--offset`; `summary` takes `--top`; `freshness` takes `--root` |
| `install`, `uninstall` | `claude` or `codex`, `--dir` (the repository, default `.`), `--dry-run` |
| `verify` | `--report`, `--root` (default `.`), `--workspace-base` (a report whose `containment_root_supplied` is true needs it — see [Verifying a report analysed under a wider boundary](#verifying-a-report-analysed-under-a-wider-boundary)) |

### The command line is also a library

`muundo_cli::run()` is `muundo`. A binary that adds languages or subcommands
calls `run_with` and keeps every command, flag, exit code and refusal by
construction:

```rust
fn main() {
    muundo_cli::run_with(
        muundo_cli::Program::new("my-analyzer", env!("CARGO_PKG_VERSION"))
            .language(Box::new(Fortran))
            .global_arg(clap::Arg::new("licence").long("licence").value_name("PATH"))
            .before_run(licence_gate)
            .info(licence_info)
            .hide("install")
            .hide("uninstall")
            .command(clap::Command::new("licence"), show_licence),
    );
}
```

| Method | What it adds |
|---|---|
| `language(module)` | A [language of its own](#languages-defined-in-another-crate), registered before the command line is read |
| `command(command, run)` | A subcommand beside `muundo`'s; `run` gets its matches and returns the exit code |
| `global_arg(arg)` | An option every command accepts, before or after the subcommand, as `-v` is. Its value is read by its id from the matches `run`, `before_run` and `info` are given |
| `before_run(check)` | A check run before every command — see below |
| `info(fields)` | Keys added to `info`'s `data`, after `muundo`'s own and never in place of one |
| `hide(name)` | Takes one of `muundo`'s subcommands out: not in `--help`, and refused as an unknown subcommand, exit `2` |

`run_with` does things in this order: registers the languages, reads the
command line, runs `before_run`, records the program, runs the command.

**`before_run` is where a program looks at the tree.** It is called with an
`Invocation`: the subcommand's words (`analyze`, `snapshot save`, or one the
program added; a JSON request's `command` for `--input`), the tree it names
(`--root`, `--current`, or the request's `root`), the languages it names, and
the matches — the whole command line and the subcommand's own. The languages
are registered by then, so `discover_source_files` sees the program's files. A
check that returns `Err(Refused::new(reason, message))` stops the command
before anything is read or written: `{"ok": false, "error": message,
"reason": reason}` on stderr, exit `2` unless `with_exit_code` says otherwise.
`Invocation::record(key, value)` adds a detail to every report of the run.

The same check made in `main` before `run_with` reads the list of languages
while none is registered, sees none of the program's files, and makes
`run_with` refuse to start: `invalid_configuration`, naming `before_run`.

`info` names the program; its reports name it too, in
`analyzer_provenance.program`, with what `before_run` recorded. `muundo` itself
records nothing there, and keeps every byte of its own answers.

`--languages` left out means every grammar is tried. Naming the languages you
care about is faster and keeps `skipped_files` to files that really failed,
rather than files of a language you never wanted.

### The parse cache: only the files that changed are read again

**An analysis after a commit does not start from nothing.** Two things are
kept between analyses of a tree, in the same directory:

- **What each file says about itself** — its entities, its calls as written,
  its imports, its symbol table. A file is read back only when four things are
  unchanged: its bytes (BLAKE3), its name in the report, the options that
  decide what is extracted, and the engine build — a digest of muundo's own
  source taken when it is compiled, not the version number, which does not
  move between commits.
- **Each call's answer, with everything it read** to give it: the tables of
  declared names, the imports, the configurations and marker files the import
  resolver looked at. An answer is reused only where every one of those reads
  still answers the same, so after an edit only the calls the edit can reach
  are resolved again — the calls of the edited file, and the few elsewhere
  that read a name it declares. This covers the first resolution of each call,
  the first pass that follows chains of calls, and the last rules (operators,
  calls Python makes); the passes between them run in full.

The report is the one a cold run gives, but for when it was made:
`extracted_at` and `analyzer_provenance.analyzed_at` are the time of each run,
so two runs are never byte for byte alike, cache or not. Everything else is
identical — `snapshot_id`, `file_hashes`, the entities, dependencies, call
edges and their resolutions, the metrics, `skipped_files`, the rest of
`analyzer_provenance`. `repository_name` is the name of the directory
analysed: the same tree analysed again under another name says so there,
with the same `snapshot_id`. On a tree of 1,794 files, a warm analysis after a one-file edit takes about 2.5 s where it took
4.1 s before call answers were kept. `-vv` logs how long each step took and
how many answers were reused.

An entry that cannot be read — damaged, truncated, from another layout — is a
miss, never an error: the file is parsed, or the call resolved, as if nothing
was kept. Adding or removing a file resolves every call again. `verify` never
uses the cache, so a report made with it is checked against a clean parse.

**Where it lives.** `MUUNDO_PARSE_CACHE_DIR`, else
`$XDG_CACHE_HOME/muundo/parse`, else `~/.cache/muundo/parse` — never the temp
directory, where another user could write what this one reads. The entries
are binary; on a tree of 1,794 files they take about 50 MB, the kept call
answers about 26 MB, and a kept report (below) about 28 MB. Entries nobody reused for 30 days, and the directories of other
builds unused for 7, are removed once a day. `--no-parse-cache` turns it off
for one command; `-v` logs how many files were read back and how many parsed.

**Filling an empty cache costs little memory.** The answers of an analysis are
written as they are worked out, each call's answer encoded at once with its
strings and reads kept once, and a store that grows past 32 MiB is put in a
temporary file beside the final one (`.<pid>.<n>.entries`), then closed and
renamed into place. The first analysis of a tree therefore peaks about 15 %
above one that keeps nothing (2.2 GiB against 1.9 GiB on 3 043 Rust files), where
it used to peak more than twice as high. Nothing about the answers read
back changes, and neither does the layout of the store.

The library leaves it off: `analyze` parses every file, and
`analyze_with_parse_cache` takes a `ParseCache` explicitly. The Python
binding, the HTTP server and the MCP server go through it by default, opened
once per process (`ParseCache::shared`); `MUUNDO_PARSE_CACHE=off` turns it off
for a process, and `MuundoAnalyzer(..., cache=False)` for one analyzer. Each
caller that analyses a tree differently — under another containment root, say
— keeps its own call answers, so the command line and a server analysing the
same tree do not undo each other's.

### A report served again only where nothing moved

`muundo analyze` serves the last report of the tree again — with the time it
is served at, and nothing else changed — when nothing it was made from has
moved. On a tree of 1,794 files that answers in about 0.3 s instead of 3.

What is kept is the answer exactly as it was printed, written to the cache
while it is printed: keeping it costs no extra work beside photographing the
tree, about 40 ms on that tree, and giving it again costs reading it. It needs
the parse cache, where the answer is kept; `--no-report-reuse` analyses
anyway, and an answer written as a view (`--fields`) or as a graph is never
kept. The library analyses unless its caller asks: `ReportReuse::begin`, then
`given_again`, else `finish` and write the answer to `ToKeep::writer`.

Nothing moved means all of this, checked afresh each time:

- the same engine build, the same options, the same `MUUNDO_*` environment and
  the same root;
- every file of the tree, byte for byte: not only the sources, but every file
  the walk sees, hidden files included (`.git` aside), and the target of every
  link. A changed `README.md` is enough to analyse again;
- every look the analysis took beside the sources: each configuration it read
  (even one in a directory `.gitignore` leaves out, inherited with
  `extends`), each marker file it looked for, each path it made canonical;
  these are `tsconfig.json` and `jsconfig.json` and what they `extend`,
  `package.json`, `go.mod`, the nearest `Cargo.toml` declaring a package (for
  its default features), and whether `pyproject.toml`, `setup.py`,
  `__init__.py`, `lib.rs`, `main.rs` and a `src` directory are there — and
  the `.gitignore` and `.ignore` files decide which files are read at all.
  A caller keeping its own copy of a report checks at least these;
- the evidence the report carries for `verify`: each place it found no
  configuration is still empty, and each configuration it read still hashes to
  what it recorded.

A report is kept only when the tree photographed before the analysis is the
tree photographed after it, so a file edited while the analysis read it is
never served again; and only when it was printed whole, so an answer cut
short is not kept either. An analysis with a language server (`--lsp`), a Python
environment (`--python-env`) or a TypeScript library (`--typescript-lib`)
reads outside the tree, and is never served again.

The photograph reads no more than the analysis may: counted over every file
it sees, not only the sources, a tree past the analysis's file count or total
bytes is not photographed, and is analysed each time — or refused, as it would
be without the cache. The default limits leave room for most repositories; a
server whose limits are tight serves fewer reports again.

**The Python binding and the servers serve a report again too.** They hold
the report rather than print it, so `analyze_reusing` reads the kept answer
back into a report, and keeps a new one on a thread of its own once the
analysis is done — the caller does not wait for it. Each keeps its own answer,
apart from the command line's. On that tree, over HTTP: 31 s from nothing, 3.5 to
5.5 s after a one-file edit, 1.3 s for an unchanged tree, each report the one
`MUUNDO_PARSE_CACHE=off` gives, but for the time it was made.

### The snapshot store: an analysis that survives

**Without it there is nothing to compare against.** The tree you analysed
yesterday is gone; re-analysing gives you today's. `muundo snapshot` keeps
reports so a base still exists after the code moved on.

```sh
muundo snapshot save --root . --ref base --revision "$(git rev-parse HEAD)"
# … the code changes …
muundo snapshot save --root . --ref head
muundo diff --before @base --after @head
```

| Command | What it does |
|---|---|
| `snapshot save` | Analyse a tree (or take `--report FILE`) and keep it. Prints the id, and `reused: true` when the store already held exactly this analysis |
| `snapshot list` | What the store holds, newest analysis first, with the names pointing at each. Analyses that share a second are ordered by when each was stored, so `prune` keeps the ones a reader would call newest |
| `snapshot show <id\|name>` | The record: tree, time, engine, label, revision, size |
| `snapshot ref <name> <id\|name>` | Point a name at a snapshot |
| `snapshot prune --keep N [--max-age-days D]` | Keep the newest `N` of each tree, and everything a name pins |

**Where it lives, and why not in the tree.** `MUUNDO_SNAPSHOT_DIR`, else
`$XDG_CACHE_HOME/muundo/snapshots`, else `~/.cache/muundo/snapshots` — never
under the analysed root. A store inside the tree would be read by the next
analysis and change the very snapshot it holds.

**A snapshot is found by its id, by an unambiguous prefix of eight characters
or more, or by a name.** A name is how a person says "this one is the base",
and it is the whole answer to which snapshot that is: a base is a decision, not
something a tool can infer from a commit graph it cannot see. `--revision` is
recorded beside it as context, never as identity.

**A pinned snapshot is never collected.** `prune` reports what it kept and why,
because a comparison that works today must not stop working because somebody
analysed the tree ten more times.

**Saving the same analysis twice writes it once.** The id covers the sources,
the configuration and the engine, so the same id means the same report — and a
different engine or different options simply give a different snapshot, which
can never be mistaken for the first.

A snapshot of muundo's own `core/` is 11 MB and takes 1.0 s to save; the store
is uncompressed, so `--keep` is what bounds it.

### Asking a snapshot one question

`muundo query` answers from an **index** written beside each snapshot — the
declarations, the call edges and the totals, without the bodies, the snippets
or the state-flow points. Measured on a 259 000-line tree: **85 ms**, where
analysing it to answer the same question takes **3.90 s**.

```sh
muundo query search load catalog                  # every name holding both words
muundo query callers stamp_call_resolution        # who calls it
muundo query callees analyze --depth 2            # what it reaches, two hops
muundo query impact core/src/index.rs --depth 2   # what a change to it reaches
muundo query entity Catalog.rank                  # what it is, and where
muundo query file core/src/diff.rs                # what a file declares
muundo query files --under core/src/              # which files the tree holds
muundo query summary --top 10                     # the tree from above
muundo query freshness --root .                   # is the snapshot still true
```

Every query takes `--snapshot` (an id, an eight-character prefix, a name or a
label; `head` by default), `--store`, and three options that make it what an
agent or a person at a terminal wants:

| Option | What it does |
|---|---|
| `--current DIR` | Answers about the tree at `DIR` **as it is now**, instead of a stored snapshot: its newest snapshot while the walk still finds exactly the files it read, each with the bytes it read; otherwise a new analysis, kept, which the answer says with `refreshed: true`. On muundo's own `core/`, 5.1 s the first time and 0.2 s after |
| `--excerpts` | Gives each place in the answer — a declaration, a call — the code there, up to 8 lines and never past the declaration's end, read from the snapshot's own tree. Only from a file that still hashes as the snapshot recorded; otherwise the place says why there is none: `changed_since_snapshot`, `missing`, `unreadable`, `not_in_snapshot` |
| `--format text` | One line saying which snapshot and how complete, then one line per place — `file:line  name` — with its code under it. `json`, the envelope, is the default |

**`search` finds the place from the words a name would hold.** Every
declaration whose name holds every word — ignoring case, `_` and `-`, so `load
go mod` finds `load_go_mod` and `rank catalog` finds `PrizeRankCatalog` — in
two stated groups: the words all in the declaration's own name first
(`matched_in: "name"`), then the ones that need its scopes or file path
(`"path"`), each by qualified name. **Nothing is ranked, so nothing is left out
for ranking low**, and a cut by `--max-items` is declared. It does not read a
question in plain language: turning "where is the catalog loaded at start-up"
into `load catalog` is the asker's step, and the one a model does well. A
ranking that compared a question's words to names put the right declaration
first for 4 of 24 questions measured on muundo's own code, and in its first ten
for 6.

**Every answer says three things about itself.**

| Field | What it says |
|---|---|
| `of` | The snapshot that answered, so the claim leads back to a verifiable report |
| `limits.complete` | True only when nothing was cut, nothing was unplaced, and the analysis behind it was whole |
| `limits.unresolved_candidates` | Calls the analysis could not place whose callee is spelled like something in this answer — each one might belong in it |
| `limits.snapshot_incomplete` | The analysis skipped files or stopped a stage early, so every count is a count over a subset |
| `limits.truncated` | What `--max-items` cut, with what it kept and what there was, and `next_offset` when more remain |

**A list too long for one answer is read in pages.** A cut list says where the
next page starts, in `next_offset`; asking again with `--offset` set to it
gives that page, and the last page has no `next_offset`. The pages of one
snapshot add up to the uncut list, in the same order, because a snapshot never
changes. To walk a whole tree, `files` lists every file the snapshot read, with
how many declarations each holds (`--under src/api/` keeps one directory), and
`file` gives each one's declarations.

**A traversal walks placed edges only.** An edge whose callee was never
resolved names a function whose home is unknown, and following it would be
inventing one — so `callers` is a **lower bound** whenever
`unresolved_candidates` is not zero, and says so rather than looking complete.

**`impact` is the reviewer's question: what does a change to this reach?**
It takes a declaration (any spelling below) or a file of the snapshot, and
answers in one document what `callers` alone could not:

| Field | What it holds |
|---|---|
| `targets` | The declarations the change covers: the one asked about and every declaration inside it (a class's methods), or everything the file declares |
| `callers` | Who calls them, to `--depth` hops, over placed calls — the same walk as `callers` |
| `subtypes` | Declarations that extend or implement one of them. A source writes the base's NAME, not its file, so a subtype is listed when one type of the tree carries that name, or when its file imports the base's file; any other is counted in `limits.ambiguous_subtypes` |
| `importers` | Files whose import resolved to one of the targets' files, with what each wrote (`./a`, `crate::index::Answer`, …) |
| `dependencies` | What the targets' files import — the ground the change stands on |
| `files_to_recheck` | Every file above, once, sorted: the list to read again |

Two more counts sit in its `limits`, and either one makes it `complete: false`:
`unresolved_imports`, the imports the analysis could not follow whose last
segment is spelled like one of the targets' files (`../gone/a` for `src/a.ts`),
and `ambiguous_subtypes`. Each is an importer or a subtype that might be
missing. On muundo's own `core/`, `impact` of `core/src/index.rs` answers in
0.11 s.

**A name is written the way a person writes it.** The qualified name
(`src/rank.rs::Catalog::rank`), the short name (`rank`), or the name with the
scopes around it — `Catalog::rank`, `Catalog.rank`, `pkg.Catalog.rank` —
matched against the end of the qualified name, segment by segment. One
declaration is the answer. Several are refused with `entity_ambiguous`, and the
sentence names them (the first ten, and how many there are): two declarations
called `run` are two different questions, and answering with one would be a
guess. Nothing of that name is `entity_not_found`.

**A label is a name too.** `--snapshot before-the-release` finds the snapshot
saved with `--label before-the-release`, after the names `snapshot ref` sets
and an exact id; a label several snapshots carry is refused as
`snapshot_ambiguous`, naming them.

**`freshness` is the cheap half of a verification.** It re-reads the files the
snapshot listed — 0.003 s for muundo's own `core/` — and exits non-zero when
any has changed or gone. Every answer carries the caveat: a file **added**
since is not in the manifest, so nothing here looks at it, and a metric edited
while its file's bytes were left alone reproduces perfectly. `verify` answers
both; this answers "is it still worth reading".

**An index is built when a snapshot is saved**, from the report already in
hand. A snapshot stored before indexes existed is indexed the first time it is
asked, and an index written by an older recipe is rebuilt rather than read: a
field that moved is a wrong answer, not a missing one.

### An agent, told once where it reads

`muundo install claude` (or `codex`) tells an agent muundo is here, and
`muundo uninstall` takes it back:

| Agent | Where the server is declared | Where the agent is told what it answers |
|---|---|---|
| `claude` — Claude Code | `.mcp.json` in the repository, `mcpServers.muundo` | `CLAUDE.md` |
| `codex` | `config.toml` in `$CODEX_HOME` (else `~/.codex`), `[mcp_servers.muundo]` | `AGENTS.md` |

The instructions are one short section between two markers: what `query`,
`architecture` and `verify` answer, how to turn a question into the words of
`search`, and that `complete: false` means "look further". **That is all it
writes.** No hook runs on every message, nothing is injected into a
conversation, nothing counts tokens: the agent is told once, where it is meant
to read, and decides. Claude Code asks you to approve a server a repository
declares before it runs it.

The command is `muundo-mcp` when your `PATH` finds it — `.mcp.json` is
committed, and a path on your machine means nothing on a colleague's — else
the one beside the `muundo` you ran. Every write is idempotent; other servers
in the same file and everything outside the markers are kept; `uninstall`
removes the entry and the section, and a file that held nothing else with
them. An `[mcp_servers.muundo]` someone else wrote in `config.toml` is refused
rather than replaced. `--dry-run` says what would change and writes nothing.

### A diff: what changed, and how far the answer holds

`muundo diff --before A.json --after B.json` compares two reports. On a
one-function edit in muundo's own `core/` it answers in **5 KB** against an
11 MB report.

A caller holding both reports in memory writes neither to disk:
`--before - --after -` reads them from standard input, one after the other,
the earlier first, and anything after the second is refused
(`invalid_request`).

| Field | What it says |
|---|---|
| `before`, `after` | The two `snapshot_id`s compared. A claim here is worth what those two snapshots are worth |
| `analyzer` | Present only when the ENGINE differs between the two snapshots — read it before anything below it |
| `files` | Paths added, removed, or hashing differently |
| `entities` | Declarations added, removed, or changed — each change naming its file, its line and which fields differ; `moved` counts the ones that only shifted position |
| `calls` | Call edges added or removed, as `caller -> callee`; `moved` counts the ones that only changed line |
| `dependencies` | Import and other edges added or removed |
| `metrics` | Per-entity metrics that moved, one row per metric |
| `scores` | Whole-tree scores that moved: fragility, doc coverage, risk index, production |
| `module_use_def_changed` | Modules whose use/def chains differ, by name |
| `completeness` | Files newly skipped, stages newly partial, and `later_snapshot_read_less` |
| `revalidate` | What to look at again — see below |
| `reached_from` | Each changed or added declaration with the entry points and the tests that reach it — see below |
| `unexplained_fields` | Differences nothing above accounts for |
| `truncated` | Every list `--max-items` cut, with what it kept and what there was |

**A diff between two engine builds is not a diff of the code.** A parser
upgrade reads the same bytes differently: entities appear, edges resolve where
they did not, metrics move, and nobody touched the source. The snapshot id
already covers the engine, so two such analyses can never be confused — and
when a diff spans them it says so in `analyzer`, before the lists.

**A NAME DOES NOT ALWAYS IDENTIFY A DECLARATION, and the diff does not
pretend it does.** Three nested `cmd` functions in one test share a qualified
name; a class can carry two methods the grammar spells the same; an anonymous
handler is named `<route_handler#10>` by WHERE IT SITS. So same-named
declarations are paired rather than looked up: identical bodies first, by their
content digest, then what is left in source order. Three consequences a reader
should expect:

* a name may appear **more than once** in `added`, `removed` or `changed` —
  two declarations sharing a name are two declarations;
* each `changed` entry carries `line_number`, which is what tells the siblings
  apart when the name cannot;
* a synthetic name whose NUMBER moved because something was inserted above it
  counts as moved, not changed. Its number is a position.

**A declaration that only moved is not a declaration that changed.** Inserting
one function shifts every declaration below it, and every line number recorded
inside their bodies with them. Those are counted in `entities.moved`, not listed:
on a three-file change to muundo's own `core/`, 32 declarations differed and
**31 of them had only moved**. What survives the filter is substance — a
signature, a body, a visibility, a parameter that is now read. A list of lines
(`use_lines`) is compared by its length, so a variable read twice where it was
read once still shows up.

**`revalidate` is the part a generic differ cannot produce.** It walks back up
the call graph from what changed — `--depth` hops, one by default — and then
says how far that answer can be trusted:

```json
"revalidate": { "depth": 1, "entities": ["m.py::run"],
                "unresolved_candidates": 4, "complete": false }
```

The walk uses edges resolved `in_tree`, because an edge that was never placed
cannot be walked. `unresolved_candidates` counts the calls this analysis could
NOT place whose callee is spelled like something in the set — each one might be
a caller nobody listed. When it is not zero, `complete` is false and the list is
a **lower bound** on what to re-check, which is the honest thing to hand a
reviewer.

**`reached_from` says where a change runs.** The first question a reviewer
asks of a change is whether it runs on every request, every login, at
start-up — and which tests exercise it. For each declaration that changed or
was added, the diff walks up every placed caller of the later snapshot and
keeps what it meets:

```json
{ "entity": "src/acme/saas/oidc/service.py::OIDCService::may_create_members",
  "entry_points": [ { "kind": "http_route", "hops": 1,
                      "entity": "…/router.py::build_oidc_router::oidc_callback",
                      "path": ["…::oidc_callback", "…::may_create_members"] } ],
  "entry_points_total": 1, "tests": [], "tests_total": 0, "bounded": false }
```

An entry point is an entity whose `entry_point` is set: an HTTP route, a
command, an event handler, a parser of external input. `path` is one shortest
chain of calls from it down to the change, and `hops` its length. `tests` are
the declarations of test code that reach the change — a test or a helper of
one — nearest first. Ten of each are kept and the totals say how many there
were; a walk that read 5 000 callers stops and says `bounded`. It follows the
edges this analysis placed, exactly as `revalidate` does, so an empty list is
a lower bound by the same measure, and `revalidate.unresolved_candidates`
counts what it may have missed. Code that runs on every request without being
a route — a middleware's `dispatch` — is not yet an entry point.

**`unexplained_fields` is why a diff can be read instead of the report.** The
two documents are also compared whole, exactly as `verify` compares them, and
every field the structured answer actually spoke about is struck off. What is
left is named. An empty list means the structure above IS the whole difference;
a non-empty one means this build does not model that field and says so rather
than reporting "nothing changed" about two documents that are not the same.

`diff` does not verify either document — `verify` does that, against a tree. It
compares what it is given, which is why both snapshot ids travel in the answer.

**What a change does to an architecture.** `--declared FILE` (and `--format`,
as for `muundo architecture`) adds `architecture`: the two reports checked
against one declaration, and what moved between them.

| Field | What it says |
|---|---|
| `verdict_before`, `verdict_after` | The whole verdict on each side |
| `pairs` | Every pair of elements whose edges moved: `before`, `after`, `added`, `removed`, whether they are `allowed`, the `rule` that decides them, and the first `added_edges` and `removed_edges`. "This change adds `web → db`" is a pair whose `before` is 0 |
| `forbidden_added` | How many of the added edges the declaration does not allow |
| `rules` | Every rule (`forbid`) or requirement (`require`) whose verdict moved |

An edge is the same on both sides when its kind, its file and what it names
are — not its line, which an edit above it moves. A renamed file is its edges
removed and added again. The exit code stays `0`: a diff describes, and
`muundo architecture` is the gate.

### An architecture: what is forbidden or required, and whether the code does it

A team decides that the web application reaches the database only through the
API. The decision is not in the code, so muundo does not look for it there: it
is **declared**, in a file a person wrote, and the code is checked against it.

```
muundo analyze --root . --boundary-contracts > report.json
muundo architecture --report report.json --declared architecture.toml
```

**The declaration** is the C4 model's — systems, containers, components, the
external systems a call leaves to, and the relationships between them —
written in whichever language the team already uses:

| Format | Extension | How code is mapped to an element |
|---|---|---|
| TOML | `.toml` | `paths`, `tables`, `serves`, `modules`, `kind`, `uses` keys |
| JSON, JSON5 | `.json`, `.json5` | the same keys |
| YAML | `.yaml`, `.yml` | the same keys |
| Structurizr DSL | `.dsl` | `properties { "muundo.paths" "web/**" }`; the `Database` and `External` tags |
| C4-PlantUML | `.puml`, `.plantuml` | `AddProperty("muundo.paths", "web/**")` before the element, or a `' muundo web paths web/**` line; `ContainerDb`, `System_Ext` |
| Mermaid C4 | `.mmd`, `.mermaid` | a `%% muundo web paths web/**` line; `ContainerDb`, `System_Ext` |
| Markdown | `.md` | its `mermaid` and `plantuml` C4 diagrams, read together, and `<!-- muundo … -->` lines |

```toml
version = 1

[[person]]
name = "player"
uses = ["web"]        # drawn, never checked

[[container]]
name = "web"
paths = ["web/**"]

[[container]]
name = "api"
paths = ["api/**"]

[[component]]
name = "store"
container = "api"
paths = ["api/store/**"]

[[container]]
name = "db"
kind = "database"
tables = ["*"]

[[external]]
name = "stripe"
modules = ["stripe"]

[[rule]]
id = "only-the-store-touches-the-database"
from = "*"
to = "db"
allowed = false
except = ["store"]

[[rule]]
id = "the-store-reaches-the-database"
from = "store"
to = "db"
required = true

[policy]
unruled = "allow"     # or "forbid": every dependency must then be declared
```

A person is in no code, so nothing about one is checked. `uses` says which
elements a person uses, for the drawing: each is drawn `Rel(player, web,
"uses")` tagged `muundo_uses`, and a drawing read back gives the person the
same `uses` rather than a rule. Only a person says it; between elements of
code, a rule does.

`paths` are globs over the paths the report records; `tables` and `serves`
are globs over table names and routes (`/api/**`); `modules` are what an
import names (`stripe` covers `stripe.api`). A route is compared as the report
records it — no host, no leading slash, a placeholder written `{}` — so
`/api/**` and `api/**` are the same pattern, and `users/*` matches
`/users/{id}`; a `{` in a pattern is a glob's alternative, not a placeholder. A file belongs to the element
whose matching pattern names it most precisely — the longest part before the
first wildcard, so `lib/saas/**` takes a file from `lib/**`, as a CODEOWNERS
file reads — and, between two equally precise ones, to the deeper element. In the
three diagram languages, a relationship (`a -> b`, `Rel(a, b)`) is allowed,
one tagged `forbidden` is not, and one tagged `required` must exist. A comment
line says the same in one line, `*` included: `muundo forbid|allow|require
<from> <to>` in PlantUML and Mermaid, and a workspace property
`"muundo.rule.1" "forbid * db"` in Structurizr, whose arrows cannot start at
`*`. A relationship tagged `muundo_observed` was drawn by muundo from the code
(see `--draw` below) and is not read.

**Which relationship decides.** Of the relationships an edge falls under —
its source inside `from`, its target inside `to`, `*` covering everything —
the one with the most specific ends decides; between two equally specific
ones, the forbidding one wins. `except = ["store"]` is an allowed relationship
from `store`, more specific than the rule it is written in.

**A required relationship** — `required = true`, which also allows it — says
a dependency must exist: "the store reaches the database". It is held by any
proven edge from inside `from` to inside `to`, whatever relationship decides
that edge. One between an element and an element inside it is refused
(`invalid_value`): such an edge is inside the outer one and is never one.

**What counts as an edge** — only what the report proves:

| `kind` | Proved by |
|---|---|
| `call` | A call placed `in_tree`, from a file of one element to a declaration in another. A call through a function the caller was handed (`placed_by: argument`) is not one: the dependency in the source is whoever handed it |
| `import` | An import resolved to a file of another element. Its `line` is the line the import statement starts on (see [What became of an import](#what-became-of-an-import)) |
| `table` | A table a file names, held by a database element. Needs `--boundary-contracts` |
| `route` | A route a file names that another element `serves`. A route alone proves a wire, not its direction, so `serves` says which end answers. Needs `--boundary-contracts` |
| `external` | An import through an external element's module |
| `inheritance` | A class that extends or implements a type another element declares, when the report proves which: an import of the file resolved to that type's file or to its package, or its full name written in the class's own declaration (`extends com.lib.store.BookStore`). A type of that name the tree declares with no such proof is `possible` |

An edge between an element and one inside it is inside that element, and
counts for neither.

**The verdict, per forbidding relationship:**

| `verdict` | Meaning |
|---|---|
| `violated` | A proven edge crosses it. `violations` lists them with file, line, what was named and `placed_by` |
| `not_excluded` | None does, and something could. `reasons` says what |
| `held` | None does, and nothing unread could |

| `reasons` | What could hide an edge |
|---|---|
| `unplaced_calls` | A call muundo could not place, from one side, names something the other side declares in a language it can call. They are in `possible` |
| `files_not_read` | A file of one side is in `skipped_files`, and could hide an edge across the rule (see below) |
| `analysis_partial` | A file of one side was read around a syntax error and could hide an edge across the rule, or a stage that spans the analysis stopped early (`partial_analysis`) |
| `calls_not_serialized` | The report was made without its call edges |
| `contracts_not_extracted` | The target is reached through tables or routes, and the report was made without `--boundary-contracts` |
| `empty_element` | An end of the rule owns no file of the report — a typo in its paths, or code that moved |

**A gap keeps open only the rules it could bear on.** A file not read, or
read around a syntax error, may hide a dependency leaving its element — any
call to a language it can call, and any table, route or external module — or a
declaration that the other side calls into, when the other side is written in a
language that can call it. A Python API cannot call into a TypeScript test, so a
recovered test leaves "the API never calls the site" held. Stages that bear on
no edge (`doc_coverage`, `state_flow_pairs`) keep no rule open.

**Which language can call which.** Each language calls its own family:
Python; JavaScript, TypeScript and ArkTS; Java and Kotlin; C#; Go. Every one of
them can also call native code (C, C++, Rust, Ada), through ctypes, wasm, JNI,
P/Invoke or cgo, and native code can call Go (`//export`). YAML calls nothing.
A file whose extension names no language muundo knows is assumed to reach
anything.

**The verdict, per required relationship** (`requirements`):

| `verdict` | Meaning |
|---|---|
| `held` | A proven edge makes it. `edges` lists them |
| `violated` | None does, and nothing unread could: the absence is proven, on the evidence a forbidding rule on the same pair would need to hold |
| `not_excluded` | None does, and something could — the same `reasons`, and the unplaced calls that might make it in `possible` |

`crossings` lists every pair of elements a proven edge goes between, with how
many edges of each kind, the relationship that decides them (`rule`) and
whether they are `allowed` — the architecture the code has, beside the one
declared.

The whole verdict is the worst of its rules and requirements, and so is the
exit code: `0` when
every rule holds, `1` when one is violated, `3` when none is violated and one
is not excluded — "nothing is proven either way". Under `unruled = "forbid"` a
rule named `unruled` collects every dependency no relationship names; under
`allow` they are listed in `unruled`, by pair of elements, as what a
declaration does not yet say.

`warnings` does not change the verdict: `empty_element`, `outside_parent` (a
file in an element's paths and not in those of the element around it), and
`no_rules` (nothing forbidden or required). `unassigned_files` counts the files no element owns.

**A declaration is refused** (`invalid_declaration`, exit `2`) rather than
half-read. Each problem carries its own code: `unparsable_declaration`,
`unsupported_version`, `unknown_element`, `duplicate_element`,
`conflicting_element` (one element given two levels or parents across the
diagrams of a document), `parent_cycle`, `invalid_pattern`, `invalid_value`,
`unsupported_directive` (`!include`, `!ref`, `!extend` and their PlantUML
kin bring in a model that is not there to check), `unsupported_statement`,
`ambiguous_relationship` (`Rel_Back`: whether it reverses the dependency or
only the arrow is not something to guess), `no_diagram`, and
`ambiguous_owner` — one file in the paths of two elements, neither inside the
other.

**A drawing of both.** `--draw FILE` also writes the declared architecture
beside the observed one, in the language the file's extension names: Mermaid
C4 (`.mmd`), C4-PlantUML (`.puml`), Structurizr DSL (`.dsl`), or a Markdown
document holding the Mermaid one (`.md`), which GitHub and GitLab render. What
was declared is drawn as declared, every element with the `muundo` lines that
map it to code. Each pair in `crossings` is one more relationship, labelled
with its edges and what decides them, tagged `muundo_observed` — and
`muundo_violated`, drawn in red, when the declaration does not allow it. The
verdict still goes to standard output, and the exit code is unchanged.

**A drawing reads back as the declaration it was drawn from.** Handed to
`--declared`, it answers the same verdict: the observed relationships are not
read, so the code does not become its own permission. Only a relationship's
name is not kept — it is the label, and reads back as `from -> to`. What a
language cannot hold so that it reads back the same is refused with
`not_drawable` rather than drawn approximately: an element name that is not an
identifier there, a pattern holding a comma, a quote or a space, an element of
no C4 level in PlantUML or Mermaid, or a container outside a system in
Structurizr. `--draw` never writes over the declaration itself. Checked on the
six reference declarations: structurizr-cli validates every `.dsl`,
PlantUML 1.2024.7 every `.puml`, and Mermaid 11.4.1's parser every `.mmd`.

**What it does not do.** It proposes no element: grouping files into
components by guessing is an answer without evidence. A `@property` read and an operator that runs a
method of the tree (`a + b`) are not calls the report records, so they are no
edge. A relationship Structurizr implies for drawing (`linkedRelationshipId`
in its JSON) is not read: only what the file declares is.

### What a `verify` verdict says

`verify` writes one object. `verified` is the whole answer; the rest is what it
rests on.

| Field | What it says |
|---|---|
| `verified` | `true` only when every re-read claim held AND a fresh analysis ran and matched |
| `checked` | How many inputs the report named: source files, configurations, and the places a configuration had to stay absent |
| `checked_source` | How many of those are source files |
| `checked_configuration` | How many are `tsconfig.json` / `jsconfig.json` files that were read |
| `checked_configuration_absent` | How many are places re-checked as still holding no configuration |
| `mismatches` | Files whose bytes no longer hash to what the report recorded, each with `expected` and `actual` |
| `missing` | Files the report names that are no longer there |
| `errors` | Files that could not be read, with the cause |
| `reproduction` | What the fresh analysis did: `state` and `reason` (below) |
| `divergent_fields` | Which source-derived fields the fresh analysis produced differently |

**`reproduction` exists because an empty list is not an answer.** The replay is
skipped when re-reading already failed, so `divergent_fields: []` alone would mean
either "nothing differs" or "nothing was compared". The verdict states which:

| `state` | `reason` | What happened |
|---|---|---|
| `matched` | `reproduced_exactly` | A fresh analysis ran and every source-derived field matched |
| `diverged` | `fields_differ` | A fresh analysis ran and `divergent_fields` names what differs |
| `diverged` | `source_workload_exceeds_report` | The tree now holds more files or bytes than the analysis that produced the report was allowed to read, so the replay could not finish: the tree grew away from its report. `divergent_fields` names the grown dimension, `source_file_count` or `source_total_bytes` |
| `not_attempted` | `claims_already_failed` | No fresh analysis ran: a hash mismatch, a missing file or a read error had already answered no, and `divergent_fields` is empty because nothing was compared |
| `not_attempted` | `resolver_absent` | No fresh analysis ran: the report was produced with a LANGUAGE SERVER, named in `analyzer_provenance.resolvers`, and a replay asks nobody. Replaying without it would compare the report against a WEAKER analysis and report the difference as the tree having changed |
| `not_attempted` | `older_schema` | No fresh analysis ran: the report is written in an older schema than this build's (its `version`), so a fresh analysis would differ in what the schema added, whatever the code. Every file was still checked: `mismatches` and `missing` say whether the code moved |
| `not_attempted` | `language_modules_differ` | No fresh analysis ran: the report's `analyzer_provenance.language_modules` are not the ones this binary registered, or not the same builds of them. A replay would read some files another way, or not at all. The binary that made the report can replay it |

`divergent_fields` is the detail behind a divergence. Read `state` to know
whether anything was compared at all.

**A report written by an older muundo still verifies its files.** A report
travels in evidence bundles that outlive the build that wrote them, so `verify`
reads its own schema and every older one, checks each file's hash, and answers
`older_schema` for the replay. A report in a NEWER schema is refused with
`invalid_report`: it may carry claims this build cannot read, and so cannot
check.

A replay stopped by a ceiling the VERIFIER imposes is a different thing: the
command refuses with `verification_workload_too_large` and writes no verdict,
because nothing was proven either way. Raise `MUUNDO_MAX_VERIFY_TOTAL_BYTES` or
`MUUNDO_MAX_VERIFY_FILE_COUNT` and run it again.

### A view: a bounded answer that says what it left out

`analyze --fields <families>` answers with a **view** instead of a report. A
full analysis of muundo's own `core/` is 11 MB; `--fields entities` is 947 KB,
and `--fields entities --max-items 3` is a few lines.

| Family | What it carries |
|---|---|
| `entities` | `entities`, without their bodies |
| `entity_bodies` | the `source_snippet` and `body_features` inside them — 3.6 MB of the 5.9 MB `core/`'s entities weigh |
| `dependencies` | `dependencies`, `dependency_cycles` |
| `calls` | `call_edges` |
| `metrics` | `metrics_by_entity` |
| `scores` | `fragility`, `hotspots`, `bridge_nodes`, `risk_index`, `doc_coverage`, `production` |
| `reachability` | `reachable_from_entry`, `module_use_def_chains` |
| `state_flow` | `state_flow_points`, `advisory_points` |
| `contracts` | `boundary_contracts` |
| `manifest` | `file_hashes`, `config_inputs`, `config_selections` — what a verifier needs |
| `metadata` | `metadata` |

**A view is a different document from a report, and it declares itself:**

```json
"view": {
  "of": "6a52e341…",
  "selected": ["entities"],
  "omitted": ["entity_bodies", "dependencies", "calls", "…"],
  "truncated": [{"field": "entities", "kept": 3, "total": 3004}]
}
```

* `of` is the `snapshot_id` of the report it was cut from, so any claim in it
  leads back to a full, verifiable document.
* A family that was not selected is **absent** from the JSON, never empty. An
  empty collection in a view means what it means in a report: there were none.
  That is the whole reason for the declaration — `call_edges: []` cannot be
  allowed to say "not asked for", "none found" and "cut short" at once.
* `--max-items N` caps every collection, and each cut is named with what it kept
  and what there was.
* `--max-bytes N` caps the answer itself — see below.

**An answer that has to fit somewhere: `--max-bytes`.** A caller that stores
the answer in a place with a size limit — a database field, a memory store
that refuses a body over a million characters — passes that limit. muundo
finds the largest `--max-items` whose answer, written out, is no longer than
`N` bytes, and answers with that one. Every list it cut is declared as
`--max-items` declares it, and the answer says which bound it chose:

```json
"fitted_to_bytes": { "limit": 20000, "max_items": 7 }
```

An answer that fits as asked is returned untouched, without the field. When
even an answer with every list emptied is larger, the command refuses with
`answer_too_large` instead of writing something over the limit. `analyze --fields`, `diff`
and every `query` take it; with `--format text` the text is what is counted.
Over MCP and HTTP, `query` takes the same bound as `max_bytes`, and so does
`muundo.diff` in Python; there the answer's JSON, written compactly, is what
is counted.

**What a view may never drop:** `skipped_files`, `partial_analysis`,
`analyzer_provenance` and `snapshot_id` ride in every view whatever was
selected. A projection may cost the reader facts; it may not cost them the
knowledge that facts are missing.

A misspelled family is refused (`invalid_request`) before the walk, naming the
families that exist — ignored, it would hand back a view with nothing in it and
no complaint. `--max-items` without `--fields` is refused for the same reason.

A view is not verifiable on its own: `verify` reads reports. Cut a view for
reading, keep the report for proving.

### Graph: a graph beside the report

`muundo analyze --graph` answers `{"ok": true, "data": {"graph": …, "report":
…}}`. `report` is the whole report, as without the flag. `graph` is a
renderer-neutral projection of it in a JSON graph shape
(`muundo/graph@1`, keys in camelCase): a picture a person can move around in, with the report beside it for the evidence a node or an edge
has no room for — metrics, hotspots, reachability, the evidence of each call.

The projection reads the report and adds nothing. It runs no analysis, picks no
layout and never turns an unresolved or external call into a relationship:

- **nodes** are the report's first 500 entities (kind and label as the report
  says them) and its first 500 boundary contracts, which are there only under
  `--boundary-contracts`. Each entity node names the file node that holds it in
  `parentId`;
- **edges** are calls, at most 2 000, and only those whose caller and callee are
  both among the entity nodes. A callee that leaves the tree has no node, so it
  has no edge;
- **`graph.provenance.attributes`** says what the picture is of and how much
  it left out: the report version and snapshot, whether it is `complete`, the
  entity, call and contract counts, `skippedFileCount`, `partialAnalysisCount`,
  and `callCoverage` — how many calls are `drawn`, how many are `inTree`,
  `outside`, `undetermined` and `unresolved`, and how many the caps dropped
  (`excludedByEntityCap`, `excludedByEdgeCap`). A picture that shows 500 of
  3 000 entities says so there.

#### Levels: units, files, entities

A call graph of a real tree is larger than 500 entities, so the graph also says
what the entities belong to. `graph.levels` lists three levels, coarse to fine.
It is an addition: `nodes`, `edges` and `provenance` keep the shape and meaning
they had, and a reader that has never heard of `levels` reads what it always
read.

```jsonc
"levels": [
  { "id": "unit", "label": "Units",
    "nodes": [{ "id": "unit:crates/core", "kind": "unit", "label": "core",
                "attributes": { "path": "crates/core", "fileCount": 12, "entityCount": 140 } }],
    "edges": [{ "id": "unit-edge:unit:crates/cli->unit:crates/core",
                "source": "unit:crates/cli", "target": "unit:crates/core",
                "kind": "calls", "weight": 31,
                "attributes": { "aggregates": "calls", "resolution": "in_tree" } }],
    "partial": { "shown": 2, "total": 2 } },
  { "id": "file", "label": "Files",
    "nodes": [{ "id": "file:crates/core/src/lib.rs", "kind": "file",
                "label": "crates/core/src/lib.rs", "parentId": "unit:crates/core",
                "attributes": { "filePath": "crates/core/src/lib.rs", "entityCount": 9, "unit": "crates/core" } }],
    "edges": [ /* weighted, between files, as between units */ ],
    "partial": { "shown": 14, "total": 14 } },
  { "id": "entity", "label": "Entities", "partial": { "shown": 500, "total": 4210 } }
]
```

- **`unit` and `file` are whole.** They are not cut by the entity budget:
  a group is how a reader finds the entities the budget left out. Their
  `partial` says `shown` equal to `total`. The `entity` level has no `nodes` or
  `edges`: they are the graph's own, and its `partial` is the cut, `shown`
  entities of the `total` the report has.
- **An edge between groups is a count.** `weight` is the number of `in_tree`
  calls from an entity of the source to an entity of the target. A call inside
  one group gives no edge, and neither does a call that left the tree.
- **A unit is the nearest directory above a file, inside the root, that holds a
  manifest**: `Cargo.toml`, `package.json`, `go.mod`, `pyproject.toml`,
  `setup.py`, `pom.xml`, `build.gradle`, `build.gradle.kts`, `*.csproj`,
  `composer.json`, `CMakeLists.txt`, `*.gpr`, `alire.toml` or
  `oh-package.json5`. Where there is none, it is the first segment of the path.
  Its id is its path from the root (`.` for the root itself); its label is the
  name its manifest declares (`[package] name`, `[project] name`, `"name"`,
  `module`) where that is read without effort, else the directory's name. The
  manifests are found by listing the directories above the files the report
  names, once each; no source is read again.
- **`provenance.attributes.levels`** lists each level's `id`, `count` (what it
  shows), `total` and `edgeCount`.

The Rust API of `muundo-core` has the two reads a viewer needs, both from the
report in hand and neither running an analysis:

- `viz::slice::project_entity_slice(report, unit_id, options)` is the graph of
  one unit: its entities, the calls among them, and, at its edge, the entities
  of other units that call into it or that it calls, marked
  `attributes.boundary = true` (`false` on the unit's own). Only calls with an
  end inside the unit are edges.
- `viz::describe::describe(report, element_ref, options)` returns evidence
  sections for a node or an edge by its identifier: an entity (location, kind,
  visibility, metrics, calls by resolution, the excerpt the report kept), a file
  or a unit (entities, files and calls by resolution), or an aggregated edge
  `file-edge:…` or `unit-edge:…` (the calls under it, caller, callee and
  `file:line`, at most 50, with the total).

`ProjectionOptions::root` is the tree the manifests are listed in; without it
every file falls back to the first segment of its path.

#### Budgets

The three caps of the entity level are set from the environment, like muundo's
other limits, and there is no option for them:

| Variable | Default | What it bounds |
|---|---|---|
| `MUUNDO_GRAPH_MAX_ENTITIES` | 500 | Entities drawn as nodes |
| `MUUNDO_GRAPH_MAX_CALLS` | 2 000 | Calls drawn as edges |
| `MUUNDO_GRAPH_MAX_CONTRACTS` | 500 | Boundary contracts drawn as nodes |

A value that is not a positive integer is refused (exit `2`) before the walk.
They are read only with `--graph` and by `muundo view`. What a cap leaves out is
counted, as before, in `callCoverage` and `levels`. Two definitions of one name
in one file share an identifier: the graph holds it as one node, and
`provenance.attributes.repeatedEntityCount` says how many were folded.

`--graph` cannot be combined with `--fields`, which deliberately leaves report
families out, and a report written this way is analysed afresh each time — see
[A report served again only where nothing moved](#a-report-served-again-only-where-nothing-moved).
`--output` shapes the single JSON object as it does for `analyze`.

### `muundo view`

`muundo view` shows the [leveled graph](#levels-units-files-entities) of a tree
in a browser: the units first, then the files of a unit, then the entities of a
file. A click on a node or an edge shows its evidence, read from the report; a
search box finds a node by name. The command analyses the tree as `analyze`
does, through the same parse cache, and takes `--root`, `--languages`
and one option of its own.

```bash
muundo view --root .                  # serve it until Ctrl-C
muundo view --root . --out view.html  # write one page to keep or send
```

**In the page:**

- The breadcrumb and `Backspace` go back up. Search finds a name at any level;
  `Enter` opens the first result.
- A selection colours what it calls and what calls it apart, each of which can
  be switched off; *Only linked* hides the rest.
- A line can stand for several calls. Selecting it lists each of them, in both
  directions, with its place and how it was resolved; a line between files or
  units lists its first 50 calls and says how many there are.
- *Browse by folder* shows the files of a unit one folder at a time, with one
  bubble per subfolder and a grey `↗` bubble per outside folder linked with it.
- *Colour by group* colours files by folder; *Hide unlinked* drops those no
  drawn call reaches or leaves; *Center on click* follows the selection.

The unit marked `(root)` holds the files no other unit does. A large tree
takes what its analysis takes, and its first view can weigh tens of megabytes.
The entities of a unit are asked for when one of its files is opened.

**Without `--out`** it listens on `127.0.0.1`, on a free port, prints the
address and tries to open it in a browser. Set `MUUNDO_NO_BROWSER` to any value
to only print it. The address carries a random token drawn for the run: a
request without it, or one that names another host, is answered `403`. Only
`GET` is served. Ctrl-C stops it.

| Route | Answers |
|---|---|
| `/` | The page and the viewer in it |
| `/graph` | The leveled graph |
| `/level/entity?parent=unit:<path>` | The entities of one unit |
| `/describe?ref=<node\|edge>:<id>` | The evidence of one element |

On a machine reached over SSH, forward the port the address names and open the
same address locally.

**With `--out FILE`** it writes one HTML page that needs no server and no
network: the viewer, the graph and the evidence of every element it draws.
**The page holds excerpts of the source: share it as you would the source.**

The entity budgets of [`--graph`](#budgets) apply. What they leave out is said
at the top of the page, which opens on a click. A served page still loads every
unit's entities on demand, within the same budget per unit; a written page only
holds what the budget kept of the whole tree.

The page shows what the report says, and proves nothing by itself: to check that
a report still describes a tree, use `muundo verify`.

The viewer is [Elili](https://github.com/kionowo/elili), embedded in the binary at
a fixed version, which `cli/assets/elili-view/VERSION` names. The licences of
what it holds are in every page's source.

### Exit codes

**A script has to tell "the answer is no" from "I could not answer".** A gate
that reads them as one thing either fails the build on a broken check, or —
worse — passes it.

| Code | Meaning | Example |
|---|---|---|
| `0` | It worked | `verify` matched |
| `1` | The command ran and the answer is **no** | the tree changed since the report; the named entity is not in it |
| `2` | You asked wrongly — fix the invocation, not the code | a root that does not resolve, a language that is not one, `MUUNDO_MAX_FILE_SIZE=abc`, a report that is not a report |
| `3` | muundo **could not answer** — nothing is proven either way | the engine failed, the answer could not be written out |
| `4` | The analysis **answered but left code out** — only with `analyze --fail-on-incomplete` | a file was skipped (too large, unreadable, outside the tree) or failed to parse |

`2` is also what the argument parser answers for a misused command line, so
"you asked wrongly" is one number whether `clap` or muundo noticed.

**A `1` from `verify` or `query freshness` is an answer, not a refusal.** The
command worked and the answer is no: it is on **stdout**, `ok: true`, with
`verified: false` (or `fresh: false`) and the files that differ, and it carries
no `reason`. Only a refusal — on **stderr**, `ok: false` — carries one.

**`4` is opt-in.** By default an incomplete analysis exits `0`: the report is on
stdout and its `skipped_files` / `partial_analysis` say what was left out, but a
gate that keys only on the exit code would not see it. Pass
`analyze --fail-on-incomplete` and that same run exits `4` instead — the report
is still written first, so a CI step can capture it and still fail the build.
An analysis that read the whole tree exits `0` with or without the flag.

### What a refusal looks like

A failure writes one JSON object to **stderr** and exits non-zero:

```json
{"ok": false,
 "error": "Cannot resolve root path '/nope': No such file or directory (os error 2)",
 "reason": "invalid_root"}
```

`error` is a sentence for a person and may be reworded at any time. `reason` is
a stable code — branch on that. **Every failure carries one.**

| `reason` | Exit | What happened |
|---|---|---|
| `invalid_request` | 2 | A flag or a JSON field asked for something that is not a thing |
| `missing_subcommand` | 2 | A subcommand is required and none was given |
| `invalid_root` | 2 | `--root` does not resolve |
| `invalid_input` | 2 | A named input cannot be read as a file (a FIFO, a device, a symlink) |
| `request_too_large` | 2 | The JSON request is over `MUUNDO_MAX_INPUT_BYTES` |
| `invalid_report` | 2 | The report is malformed, of an unknown schema, or makes claims its own manifest does not cover |
| `report_too_large` | 2 | The report document is over `MUUNDO_MAX_REPORT_BYTES` |
| `invalid_configuration` | 2 | A `MUUNDO_*` value is not a value |
| `verification_workload_too_large` | 2 | Verifying would cost more than `MUUNDO_MAX_VERIFY_FILE_COUNT` / `MUUNDO_MAX_VERIFY_TOTAL_BYTES` allow |
| `entity_not_found` | 1 | `metrics --entity` or a query names something the report does not have |
| `entity_ambiguous` | 2 | A query names a declaration several answer to; the sentence names them |
| `invalid_declaration` | 2 | The architecture declaration cannot be read, names an element it does not declare, or gives one file two owners — every problem is in the sentence with its own code (see [An architecture](#an-architecture-what-is-forbidden-or-required-and-whether-the-code-does-it)) |
| `not_drawable` | 2 | `--draw` asked for a language the declaration cannot be written in so that it reads back the same — each element is named, with why |
| `output_failed` | 3 | The answer existed and could not be written out |
| `answer_too_large` | 2 | Even with every list emptied, the answer is larger than `--max-bytes` |

The snapshot store answers with its own codes, the same ones HTTP and MCP
answer for the same failure:

| `reason` | Exit | What happened |
|---|---|---|
| `snapshot_not_found` | 1 | No snapshot answers to that id, prefix, name or label |
| `snapshot_ambiguous` | 2 | The prefix, or the label, names more than one snapshot; the sentence names them |
| `invalid_snapshot_name` | 2 | A name that cannot be a file name, or an id that is not one |
| `invalid_report` | 2 | The stored document is not a report this build can read |
| `snapshot_too_large` | 2 | The snapshot's index, or rebuilding it, needs more memory than allowed |
| `store_unavailable` | 3 | The store could not be read or written |

The command line and the server answer the same codes.

Plus the engine codes below, which the CLI and the HTTP surface both answer.

### Engine codes

One vocabulary for what the ENGINE refuses, so the same failure is called the
same thing on the command line, over HTTP, and inside a report.

| `reason` | Exit (CLI) | What happened |
|---|---|---|
| `root_outside_boundary` | 2 | The root is outside the containment boundary |
| `unknown_language_filter` | 2 | A language token matches no known language |
| `workload_too_large` | 2 | The tree crosses `MUUNDO_MAX_FILE_COUNT` or `MUUNDO_MAX_TOTAL_BYTES` |
| `containment_escape`, `containment_swap`, `containment_open_refused` | 3 | A path inside the tree broke out of the sandbox — see [Why a file was skipped](#why-a-file-was-skipped) |
| `parse_failed` | 3 | A file could not be read or decoded |
| `io_failed` | 3 | A filesystem operation failed |
| `unsupported_language` | 3 | No grammar for that language |
| `graph_failed` | 3 | The graph could not be built |
| `version_mismatch` | 3 | The pinned analyzer/grammar versions disagree with the lock file |
| `cancelled` | 3 | The analysis was stopped before it finished |

## HTTP — `muundo-server`

Seven routes:

| Route | Method | What it does |
|---|---|---|
| `/health` | GET | `{"status": "ok", "version": …}` — liveness, no analysis |
| `/info` | GET | Version and accepted language names |
| `/analyze` | POST | An analysis |
| `/verify` | POST | Check a report against the tree it describes |
| `/snapshot` | POST | Analyse a tree and keep it |
| `/query` | POST | Ask a stored snapshot one question |
| `/architecture` | POST | Check a stored snapshot against a declared architecture |

`/health` and `/info` need no key: they answer the same fixed facts to anyone
and run nothing. Every `POST` route checks `X-API-Key` first, before it reads
the body or takes an analysis slot.

The `/analyze` body:

```json
{
  "root": "/path/to/tree",
  "languages": ["rust", "python"],
  "include_call_graph": true,
  "include_doc_coverage": true
}
```

`languages` defaults to empty (every grammar). Both `include_*` default to
true.

`root` may be absolute, or relative to `MUUNDO_WORKSPACE_BASE` — the directory
this server was told to serve. Either way it is checked twice: first as
written, without touching the filesystem, against the base as you configured
it and as it resolves (so a root outside it learns nothing about the host);
then resolved, and checked against the resolved base. A relative path that
climbs out is refused like any other outside path, and so is a root that names
the base through an alias you did not configure (another symlink to it, a
Windows 8.3 short name). On macOS, `MUUNDO_WORKSPACE_BASE=/tmp/w` admits roots
written `/tmp/w/…` and `/private/tmp/w/…`; on Windows, `C:\w\…` and
`\\?\C:\w\…` are one spelling.

The other four bodies:

```json
POST /verify       { "root": "/path/to/tree", "report": { "…": "a report" } }
POST /snapshot     { "root": "/path/to/tree", "ref": "base", "revision": "abc123" }
POST /query        { "kind": "callers", "name": "connect", "snapshot": "head" }
POST /architecture { "declaration": "version = 1 …", "format": "toml", "snapshot": "head", "draw": "mermaid" }
```

**`/verify`** takes the report whole, because the machine that produced it may
be nowhere near this one. Its body cap is 64 MiB — here the report IS the body
— and the document is parsed under the same structural budget a report gets
anywhere else. It answers the verdict described under
[What a `verify` verdict says](#what-a-verify-verdict-says), with one
difference worth stating: **a failed verification is a 200.** `verified: false`
means the check ran and the answer is no. A 400 or a 413 means nothing was
checked. The containment boundary is the server's own workspace base, never a
value from the request: a caller that could name the boundary could name one
containing a tree it was not given.

**A report costs memory before it is checked.** A verification reserves, from
`MUUNDO_MAX_SERVER_BYTES`, the body plus the report decoded from it (about five
times the body) plus one analysis for the replay — in one reservation, before
the body is read. It is sized on `Content-Length`, or on the body cap when no
length is sent. A body that could never fit is refused with 413
`request_too_large` without being read; the cap is 64 MiB or what half the
memory budget can hold, whichever is smaller. When the report leaves less than
one analysis's worth of memory for the replay, the replay reads proportionally
less source, and a tree over that is refused with
`verification_workload_too_large`.

**`/snapshot`** analyses and keeps, answering `{id, reused, ref, complete}`.
**`/query`** takes `kind` — `search`, `entity`, `callers`, `callees`, `impact`,
`file`, `files`, `summary` or `freshness` — plus `words` (for `search`), `name`,
`path` (for `files`, a prefix), `snapshot`, `depth`, `max_items`, `max_bytes`,
`offset`, `top`, `excerpts`, and `root` for `freshness` alone. `offset` reads
the next page of a cut list, from its `next_offset`. `max_bytes` keeps the answer's JSON within that many
bytes, as [`--max-bytes`](#a-view-a-bounded-answer-that-says-what-it-left-out)
does on the command line. A name two declarations answer to is a 400
`entity_ambiguous`. An excerpt is read from the snapshot's own tree, and only
when that tree is beneath this server's workspace. `current` is not offered
here: a service that wants the tree as it is posts `/snapshot` first. Both use the store this server resolved at
start-up from `MUUNDO_SNAPSHOT_DIR`, never a path from a request: that would be
a place a caller could make this process write.

**`/architecture`** checks a snapshot this server stored against a
declaration sent as text — `format` is one of `toml`, `json`, `yaml`,
`structurizr`, `plantuml`, `mermaid`, `markdown` — and answers the verdict
described under [An architecture](#an-architecture-what-is-forbidden-or-required-and-whether-the-code-does-it).
`snapshot` defaults to `head`, `max_items` to 20 (at most 1000), and `draw`
adds the drawing under `diagram`. A violated rule is a 200, as a failed
verification is. A declaration that cannot be read is a 400
`invalid_declaration`, one that cannot be drawn a 422 `not_drawable`. It runs
no analysis, but it reads the snapshot back whole: it reserves what the
largest report this server admits costs decoded and takes an analysis slot,
before reading anything; a snapshot over that size is refused with
`snapshot_too_large`. Its body cap is 1 MiB.

**The guards.** `/verify` and `/snapshot` cost what an analysis costs — the
replay a verification runs IS one — so they take the same API key, concurrency
limit, request timeout and weighted memory admission as `/analyze`. A client
that disconnects stops the work. `/query` runs no analysis and takes no
analysis permit; it still needs the key. `freshness` is the one question that
touches the filesystem, and its `root` is resolved and sandboxed exactly as
`/analyze` resolves one.

The codes do not move: `invalid_report`, `invalid_root` and
`verification_workload_too_large` read the same here as on the command line,
and so do the store's own codes:

| `reason` | HTTP | What happened |
|---|---|---|
| `snapshot_not_found` | 404 | No snapshot answers to that id, prefix or name |
| `snapshot_ambiguous` | 400 | The prefix, or the label, names more than one snapshot |
| `entity_not_found` | 404 | `/query`: nothing is declared under that name |
| `entity_ambiguous` | 400 | `/query`: several declarations answer to that name; the sentence names them |
| `invalid_snapshot_name` | 400 | A name that cannot be a file name, or an id that is not one |
| `snapshot_too_large` | 413 | The snapshot's index, or rebuilding it, needs more memory than one question may hold here |
| `store_unavailable` | 500 | The store could not be read or written |
| `invalid_report` | 500 | The stored document is not a report this build can read, or conflicts with the one being saved |

Over HTTP and MCP, the `error` sentence for these codes is fixed per code and
never names a path: the store's directory is this host's layout. The detail is
written to the server's log. The command line, which runs on your own machine,
still prints it.

**An index is read within the question's memory budget.** A question reserves
twice its index ceiling (the measured cost of parsing an index and answering
from it). When the index file is missing or damaged, it is rebuilt from the
report only if that fits the same reservation — a rebuild costs about four
times the report's size. Otherwise the question is refused with
`snapshot_too_large`. Saving the snapshot again rebuilds its index, and so does
`muundo query` on the machine that holds the store.

### What a refusal looks like

Every refused request answers the same envelope:

```json
{"error": "the analyzed tree contains a path refused by the containment boundary: path resolves outside the containment boundary",
 "reason": "containment_escape"}
```

`error` is a sentence for a person and may be reworded at any time. `reason` is
a stable code — branch on that. **Every refusal carries one**: the server has no
way to build a refusal without a code, so a client never has to fall back to
reading the sentence.

| `reason` | Status | What happened |
|---|---|---|
| `invalid_request` | 400 / 415 / 422 | The body did not parse, or named a field this server does not know |
| `request_too_large` | 413 | The body is larger than this server accepts |
| `analysis_disabled` | 503 | `/analyze` is not served: no `MUUNDO_API_KEY` is configured |
| `invalid_api_key` | 401 | `X-API-Key` missing or wrong |
| `invalid_root` | 400 | The requested root could not be resolved |
| `root_outside_boundary` | 403 | The root is outside the workspace this server serves |
| `storage_not_permitted` | 403 | The root is on storage this deployment will not analyse — see `MUUNDO_ALLOW_SHARED_WORKSPACE` |
| `unknown_language_filter` | 400 | A `languages` token matches no known language |
| `workload_too_large` | 413 | The tree crosses a configured ceiling (`MUUNDO_MAX_FILE_COUNT`, `MUUNDO_MAX_TOTAL_BYTES`) |
| `parse_failed`, `io_failed`, `graph_failed`, `version_mismatch`, `unsupported_language` | 500 | The engine could not finish — see [Engine codes](#engine-codes) |
| `report_over_encoded_cap` | 413 | The report is over `MUUNDO_MAX_ENCODED_REPORT_BYTES` |
| `report_exceeds_spool_capacity` | 413 | The report is larger than the whole spool (`MUUNDO_MAX_SPOOL_BYTES`) |
| `spool_capacity_unavailable` | 503 | The spool is full of other responses right now — retry |
| `capacity_unavailable` | 503 | No analysis capacity right now — retry |
| `analysis_timeout` | 408 | The deadline passed, or the caller left |
| `report_encode_failed` | 500 | The report could not be encoded |
| `invalid_declaration` | 400 | `/architecture`: the declaration cannot be read — every problem is in the sentence with its own code |
| `not_drawable` | 422 | `/architecture`: the declaration cannot be drawn in the language `draw` names |
| `answer_too_large` | 400 | `/query`: even with every list emptied, the answer is larger than `max_bytes` |
| `internal_error` | 500 | Something in this server broke |

Plus the containment codes — `containment_escape`, `containment_swap`,
`containment_open_refused` — answered with `422` when a path inside the analysed
tree breaks out of the sandbox. Those come from the engine, and are the same
values a report's `skipped_files[].reason_code` carries.

Two codes are shared deliberately. `root_outside_boundary` is answered by the
handler and, when the path is renamed a moment later, by the engine — one
refusal, detected twice. `capacity_unavailable` covers every admission gate:
which one turned the request away is the server's business. Conversely,
`report_over_encoded_cap` and `report_exceeds_spool_capacity` are both `413` and
stay apart, because they name different settings to change.

**No refusal names a path on the server.** Not the analysis root, not the
containment boundary, not the file that was refused. A caller supplied the root
and knows it; the rest is the deployment's own layout. The path is in the
server's log, where the operator can see it.

That holds for an INTERNAL failure too. When the engine fails — a file it could
not decode, a filesystem error, a version drift — the `reason` names which
failure it was and the sentence is a fixed one for that code. The engine's own
message, which interpolates the file or the canonical root it was working on,
goes to the log and nowhere else.

And when the analysis thread PANICS, `internal_error` comes back with the same
fixed sentence. A panic message is written by whichever assertion failed, deep
inside, and it routinely names the file it was working on; it is in the log,
which is where it is worth having.

**Statuses do not move**, and a code never changes spelling once published. A
client that branches on the status keeps behaving exactly as it did; the code is
what it can branch on more precisely.

### Limits, and why they exist

`/analyze` reads a whole tree and builds a graph in memory, so it is the one
route that can be made to hurt. Its guards are configurable and default to:

| Variable | Default | What it bounds |
|---|---|---|
| `MUUNDO_ANALYZE_MAX_CONCURRENT` | 4 | Analyses running at once |
| `MUUNDO_ANALYZE_TIMEOUT_SECS` | 60 | Wall clock for producing a report |
| `MUUNDO_ANALYZE_BODY_IDLE_TIMEOUT_SECS` | 60 | Silence while streaming the response |
| `MUUNDO_ANALYZE_BODY_TIMEOUT_SECS` | 3600 | Total time to stream the response |
| `MUUNDO_MAX_SERVER_BYTES` | 4 GiB | Memory for every analysis running at once, server-wide (the response spool comes out of it when the temp dir is memory-backed) |
| `MUUNDO_RSS_AMPLIFICATION` | 160 | Memory an analysis is assumed to hold per byte of source |
| `MUUNDO_MAX_ENCODED_REPORT_BYTES` | 4 GiB | Size of the encoded report |
| `MUUNDO_MAX_FILE_SIZE` | 2 MiB | One source file; a larger one is skipped, with a reason, and the rest of the tree is read |
| `MUUNDO_MAX_FILE_COUNT` | 50 000 | Source files one analysis admits; past it the request is refused |
| `MUUNDO_MAX_TOTAL_BYTES` | 512 MiB | Source bytes one analysis reads in all; past it the request is refused. The server lowers it at startup, below |
| `MUUNDO_MAX_CALL_TEXT_BYTES` | 64 MiB | Call text one file may keep; past it, the file is read in part |
| `MUUNDO_ALLOW_SHARED_WORKSPACE` | unset | Whether to serve from storage the server cannot vouch for |

`muundo` reads the same three, and `MUUNDO_MAX_CALL_TEXT_BYTES`, with the same
defaults; a value that is not a positive number is refused (exit `2`).

**`muundo` warns before it runs short of memory.** Before an analysis it adds up
the source it would read and multiplies by `MUUNDO_RSS_AMPLIFICATION`. On Linux,
when that is more than what is available — the system's `MemAvailable`, or what
is left under a cgroup v2 memory limit, whichever is less — it prints one line
to stderr with the estimate, what is available, and the ways out
(`--no-parse-cache`, a narrower `--languages` or `--root`, more memory). It
never refuses to run: the factor is a ceiling measured on dense code, and real
trees need a third to a half of it. Elsewhere it says nothing.

**One request's cap and the server's memory are two different limits.**
`MUUNDO_MAX_TOTAL_BYTES` caps the source one request may read.
`MUUNDO_MAX_SERVER_BYTES` is shared by every analysis running at once, and each
request reserves its worst case from it: `MUUNDO_MAX_TOTAL_BYTES ×
MUUNDO_RSS_AMPLIFICATION`. So at startup the server lowers the effective
`MUUNDO_MAX_TOTAL_BYTES` to at most `MUUNDO_MAX_SERVER_BYTES /
MUUNDO_RSS_AMPLIFICATION / MUUNDO_ANALYZE_MAX_CONCURRENT` — about 6.4 MiB with
the defaults — and logs a warning when it does. Raising the concurrency therefore
lowers the largest request accepted, even on an idle server; why is in
[the design notes](DESIGN-DECISIONS.md#server-memory-admission-weighted-not-just-a-request-count).

What a client gets at each limit: a tree over the cap, 413 `workload_too_large`;
a request beyond the analyses already in flight, 503 `capacity_unavailable`; a
request still waiting for memory when `MUUNDO_ANALYZE_TIMEOUT_SECS` runs out,
408 `analysis_timeout` — the wait counts against the deadline.

### Engine caps

Five more settings bound what the engine itself keeps while it works, in every
binary that runs it. Four of them cost time when they are reached, never a
different answer; the first drops evidence, and says so in the report.

| Variable | Default | What it bounds |
|---|---|---|
| `MUUNDO_MAX_STATE_FLOW_PAIRS_PER_KEY` | 50 000 | The inject×extract function pairs evaluated for one state-flow key. Past it the weakest evidence is dropped first, and `partial_analysis` carries a `state_flow_pairs` note |
| `MUUNDO_MAX_REACH_CACHE_FACTOR` | 16 | The reachability memo of the state-flow pass, as a multiple of the call graph's node count. Past it queries walk the graph again instead of reading the memo: slower, the same answer, no note |
| `MUUNDO_REACH_CACHE_ELEMENT_CAP` | 1 048 576 | The source indices the C and C++ include-reachability cache holds in all. Past it nothing new is cached and queries walk directly |
| `MUUNDO_REACH_PAIR_CACHE_CAP` | 65 536 | The `(from, to)` answers remembered for the targets that did not fit the cache above; the least recently used is evicted first |
| `MUUNDO_RESOLVE_MEMO_CAP` | 262 144 | The entries of the shared `(source file, import target)` resolution memo, a few hundred bytes each |

A value that is not a number falls back to the default, and so does `0` for the
first four. The two include-cache caps exist so a test can force the over-budget
path on a small tree; a deployment has no reason to set them.

Other `MUUNDO_*` names you may meet in the source are not settings:
`MUUNDO_LOCK_TS_*` and `MUUNDO_SOURCE_FINGERPRINT` are written by the build
script and read by the compiler, so they are fixed when muundo is built, and
`MUUNDO_TEST_*` belongs to muundo's own tests.

### `MUUNDO_ALLOW_SHARED_WORKSPACE`

Discovery walks by path, so the analysis root has to stay put while it runs —
see [The root must not change while the analysis runs](#the-root-must-not-change-while-the-analysis-runs).
On local storage the only thing that could move it is already on the host. On a
network or shared mount, anyone who can write to the export can, which is a
different proposition. So the server classifies the storage and refuses to serve
from what it cannot vouch for.

**Accepted values.** `1`, `true`, `yes`, `on` accept it. `0`, `false`, `no`,
`off` refuse it, which is also what leaving it unset does. Case does not matter
and surrounding spaces are ignored.

**Anything else stops the server**, with a message naming the variable and the
value. `MUUNDO_BIND_ALL` is read the same way: every on/off setting of the
server takes the same words.

**What is refused by default:** NFS, CIFS/SMB, SMB2, AutoFS and 9p — storage
another party can change — and **anything the server could not classify**: an
unlisted filesystem, a probe that failed, or a platform where there is no probe.
Classification uses `statfs(2)` and exists on Linux only, so **on any other
platform the server needs this variable set in order to start at all**. Not
knowing is not the same as being safe.

**What enabling it does and does not do.** It accepts that the set of files
_offered_ to the analysis is not under the server's control: a root replaced
mid-walk is walked as its replacement, and a mount nested inside the tree is
analysed through rather than stopped at. It does **not** weaken per-file
containment — every file is still resolved and checked against the boundary
before it is read, so nothing outside the boundary reaches a report either way.

With it unset, a nested mount is not entered, and the report says so: the mount
appears in `skipped_files`, a `file_discovery` note is raised, and
`is_complete()` answers false. Which storage a directory is on is read as the
device id on Unix and as the volume serial number on Windows — the same
question, asked the way each platform answers it.

`MUUNDO_MAX_TOTAL_BYTES` is **one** budget covering everything an analysis
reads: source files and the configuration files that resolve their imports
(`tsconfig.json`, `jsconfig.json` and the whole `extends` chain). A configuration that does not fit is skipped and
resolution degrades; the analysis does not fail.

### What `verify` may spend

| Variable | Default | What it bounds |
|---|---|---|
| `MUUNDO_MAX_REPORT_BYTES` | 512 MiB | How long the report DOCUMENT may be |
| `MUUNDO_MAX_REPORT_NODES` | 64 Mi | What that document may EXPAND INTO |
| `MUUNDO_MAX_VERIFY_FILE_COUNT` | 200 000 | How many inputs a report may ask to be re-read |
| `MUUNDO_MAX_VERIFY_TOTAL_BYTES` | 8 GiB | How many bytes verification may read, ACROSS both its hashing and its re-analysis |
| `MUUNDO_MAX_SPOOL_BYTES` | derived | Disk the HTTP server uses to spool a large report |

`MUUNDO_MAX_REPORT_BYTES` bounds the document `verify` reads; `MUUNDO_MAX_REPORT_NODES`
bounds what that document expands into. **They are independent**: raising one
does not move the other, and a document is refused by whichever it actually
crosses — by name. Whitespace is document without being
structure, and the second is the one an untrusted report controls: a report can be small at the top
— every list within its cap — and enormous underneath one of them. Every element,
map entry, string and metadata node is charged against one allowance for the
whole report as it is built, and crossing it stops the parse.

`MUUNDO_MAX_VERIFY_TOTAL_BYTES` is **one aggregate ceiling for the whole
verification**, not a fresh budget per phase. Verify does two things that read
bytes — hashing the files the report listed, then re-running the analysis to
reproduce it — and the re-analysis reads from what the hashing LEFT, so the two
together never read more than the ceiling. A report whose two phases each fit but
whose combined bytes cross it is refused as `verification_workload_too_large`
(the ceiling is the verifier's, so the report is not blamed); raise the ceiling
to verify a report that large. The re-analysis is also clamped to the report's
recorded file-count and per-file caps, never above the verifier's.

**On a server, the re-analysis is clamped to what the request reserved.** A
verification takes the same memory permit an analysis takes, and the replay IS an
analysis — so `muundo-server` and `muundo-mcp` cap its source bytes, file count
and per-file size at their own per-analysis ceilings rather than at
`MUUNDO_MAX_VERIFY_TOTAL_BYTES`. A report recorded under wider ceilings still
verifies; it stops at the server's clamp, and the answer is
`verification_workload_too_large` because the ceiling is the verifier's and not
the report's fault. On the command line the two numbers are the same, so nothing
changes there.

**A verification that is stopped answers `cancelled`, exit 3** — the same code an
interrupted analysis answers, because it is the same event. The hashing phase
checks for it inside the read loop and not only between files: one file can be the
whole workload, and a check between files would leave it running after the caller
had gone. A command line has nobody to disconnect and no timeout, so only the
HTTP and MCP surfaces can produce it (HTTP answers 499).

The server ceiling covers three things, and they are added up at startup:
analysis memory, the read buffers of responses being streamed, and the spool.

A response that a slow client is still reading holds a read buffer, and those
bytes stay charged against the ceiling for as long as they exist — including
after the server has finished reading the file, while the data waits for a
client that is not collecting it. So a room full of slow clients cannot push the
process past `MUUNDO_MAX_SERVER_BYTES`. Under pressure the server reads in
smaller batches; at the ceiling it refuses a response rather than exceeding it.

The idle timeout is the primary guard; the total one is deliberately generous,
because a legitimate report over a very large tree takes a long time to send.

Other settings:

| Variable | What it does |
|---|---|
| `PORT` | The port it listens on. Default `8080` |
| `MUUNDO_API_KEY` | Requires callers to present it. **Unset means no key is configured** — never a key whose value is the empty string |
| `MUUNDO_BIND_ALL` | Listen on all interfaces instead of loopback. Refused at start-up unless `MUUNDO_WORKSPACE_BASE` is also set. Read like `MUUNDO_ALLOW_SHARED_WORKSPACE`: `1`/`true`/`yes`/`on` or `0`/`false`/`no`/`off`, and anything else stops the server |
| `MUUNDO_CORS_ORIGINS` | Allowed browser origins. `*` means any origin (no credentials are ever allowed); an unknown value is skipped, never a boot panic |
| `MUUNDO_WORKSPACE_BASE` | Confines an analysed `root` to a directory |
| `MUUNDO_TS_STATEFLOW_STRATEGY` | Default TypeScript state-flow extraction |

`MUUNDO_WORKSPACE_BASE` is the one to set before exposing the server: without
it, `root` is any path the process can read, and a relative `root` is relative
to wherever the server was started. Because that pairing is what keeps the
server confined, `MUUNDO_BIND_ALL` without `MUUNDO_WORKSPACE_BASE` is refused at
start-up rather than left as a silent host-wide exposure.

### Put it behind a reverse proxy

The server speaks plain HTTP and has **no TLS of its own**. The `X-API-Key` it
checks crosses the wire in clear, so anything past loopback belongs behind a
reverse proxy (nginx, Caddy, a cloud load balancer) that terminates TLS. The
proxy is also the right place for per-client rate limiting and for refusing
oversized or slow requests; the server bounds request bodies, analysis
concurrency and — since it reads its own header-timeout — a stalled connection,
but a proxy in front is the assumed deployment. There is **no authorization
beyond the single API key**: every holder of the key can analyse every path
inside `MUUNDO_WORKSPACE_BASE`, so a deployment serving more than one tenant
runs one instance (or one base) per tenant, or validates `root` in the proxy.

## MCP server

`muundo-mcp` exposes the engine as tools an AI agent can call, over the Model
Context Protocol (stdio transport). An MCP client spawns the binary and speaks
JSON-RPC on its stdin/stdout; register it like any other stdio MCP server:

```json
{
  "mcpServers": {
    "muundo": { "command": "muundo-mcp" }
  }
}
```

Tools: `analyze` (full report), `fragility`, `hotspots` (`top_n`, default 10),
`metrics` (by entity qualified name), `verify`, `snapshot`, `query`,
`architecture`, `info`. The first four take a `root` path; `analyze` also
takes optional `languages`, `include_call_graph`, `include_doc_coverage`.

**`architecture` lets an agent check its change against the architecture the
team declared** before it is reviewed. It takes the declaration as text
(`declaration` and `format`) or as a file under the boundary (`declared`), the
report as a file under the boundary (`report`) or a stored snapshot
(`snapshot`, default `head`), `max_items`, and `draw` for a diagram under
`diagram`. It answers the verdict described under
[An architecture](#an-architecture-what-is-forbidden-or-required-and-whether-the-code-does-it);
a refusal ends with `(invalid_declaration)` or `(not_drawable)`. It runs no
analysis, and takes an analysis's memory permit, because a report read back
whole is what an analysis holds.

**`snapshot` and `query` are how an agent stops paying for the same analysis.**
`snapshot` analyses a tree and keeps it, naming it with `ref`; `query` then
answers from the index beside it — `search`, `entity`, `callers`, `callees`,
`impact`, `file`, `files`, `summary`, `freshness`. A list cut to fit gives
`next_offset`, and asking again with that `offset` gives the next page, so an
agent can read any list whole without a shell: `files` names every file, `file`
what each declares, `callers` every caller, page after page. With `current` (the repository root), `query`
answers about the tree as it is now and keeps the snapshot itself, so an agent
never has to; `excerpts: true` adds the code at each place, and `max_bytes`
keeps the answer within what the agent can take in, refusing with
`(answer_too_large)` when nothing fits. `muundo install`
declares this server to Claude Code or Codex — see
[An agent](#an-agent-told-once-where-it-reads). Measured: 85 ms on a 259 000-line tree, where
re-analysing to answer the same question takes 3.90 s. The store is the
server's own, so no path travels in a tool call.

**`verify` is the one an agent needs most and could not reach.** Every other
tool answers "what is in this code"; this one answers "is what I was told still
true", which is the question an agent acting on an earlier answer has. It takes
`root`, `report` (a path to the report JSON) and an optional `workspace_base`,
and answers the verdict described under
[What a `verify` verdict says](#what-a-verify-verdict-says).

The report path goes through the same confinement as `root`: with a boundary
configured, a report outside it is refused before it is opened. A verification
costs what an analysis costs — the replay is one — so it takes the same memory
permit as every other tool, and cancelling the request stops the replay.

It **reuses the engine** — the same path containment, resource limits and
recursion guards as the CLI and the HTTP server; it re-implements none of them.
A tool failure comes back as an MCP tool error (`isError: true`) carrying the
engine's stable code and a path-free message, never a filesystem path.

**Confinement — secure by default.** Every `root` an agent names is confined
beneath a directory unless the operator opts out of confinement in so many
words. Set `MUUNDO_WORKSPACE_BASE` to confine to that directory (exactly as the
HTTP server does). With **neither** variable set, `root` is confined to the
**current working directory** — the secure default, not open access. To let a
tool analyse any path the process can read, set `MUUNDO_ALLOW_UNRESTRICTED=1`
and no base; that, and only that, is unrestricted. It is resolved once at
start-up: setting both is contradictory, an empty or non-resolving base or an
`MUUNDO_ALLOW_UNRESTRICTED` that is not `1` is a **start-up failure** (non-zero
exit) — never a silent fall back to opening every readable path. A configured
boundary rejects a `root` that is a sibling or a parent of it.

Requests are read as size-capped frames and tool results are size-capped, at
32 MiB: a full report of a large tree (a tree of about 1,800 files is about 80 MB) does not fit.
It comes back as a tool error ending `(answer_too_large)` that says what to ask
instead — `snapshot` once, then `query` for the part wanted, bounded by
`max_bytes` and read in pages with `offset` — or how to narrow the analysis: fewer languages, `fragility`, or
a subdirectory `root`. The `analyze` tool's description says so too, so an
agent can choose before it asks. The input
loop stays responsive while an analysis runs AND while its response is encoded:
both the analysis and the serialisation-and-escaping of a large report run on a
blocking worker, never on the event loop, so `ping`, `tools/list` and
`notifications/cancelled` are answered or acted on immediately throughout. The
response line is built in a single buffer (envelope plus escaped body, never a
second full-size copy); a request cancelled mid-encode stops within a bounded
interval. Analyses run under a concurrency ceiling, and a malformed JSON-RPC
frame — invalid UTF-8, a missing `2.0` marker, a non-string method, an illegal
id — is answered with the matching JSON-RPC error, never rewritten or acted on.
Diagnostics go to stderr; stdout carries only protocol.

**The handshake is required.** A client must complete the MCP lifecycle before
using tools: send `initialize` — whose parameters are a closed, fully-typed
object (`protocolVersion`, `capabilities`, `clientInfo`), rejected with
`invalid_params` if an array, incomplete or wrong-typed — then the
`notifications/initialized` notification. `tools/list` or `tools/call` before
that is refused as `invalid_request`, a second `initialize` is refused as a
duplicate, and only `ping` and cancellation are answered in the meantime. `ping`
and `tools/list` take no parameters and reject any.

**A notification with the wrong parameters does nothing.** A notification
carries no id and is never answered, so a malformed one cannot be rejected — it
is silently ignored, which means its side effect must not happen. The parameters
of `notifications/initialized` and `notifications/cancelled` are parsed to the
protocol shape first, and only a clean parse acts. `notifications/initialized`
takes no operative parameters (an optional `_meta` object is the only field
allowed); an unknown key, or a `_meta` that is not an object, leaves the
handshake un-advanced. `notifications/cancelled` needs a `requestId` that is a
string or a number (its optional fields are `reason` and `_meta`); an array or
object id, an unknown key, or a missing `requestId` cancels nothing. Neither
accepts arbitrary arrays or objects in place of the typed shape.

**Weighted memory admission.** Counting only how many analyses run at once is
not enough: an analysis retains far more than the source it reads (tree-sitter
parse trees and the extracted graphs amplify the input, measured ~150× on dense
code), so a couple of maximum-size inputs can exhaust RAM. The MCP server holds
the same weighted budget the HTTP server does. It reserves a fixed slice for the
per-worker response encoders, the output queue, and the pending-job queue, then
sizes a memory semaphore from what remains so that the worker count's worth of
worst-case analyses fit underneath — reducing each tool's effective
`max_total_bytes` to match, and holding each reservation until the report has
been encoded and dropped. `MUUNDO_MCP_MAX_MEMORY_BYTES` (default 4 GiB) sets the
ceiling and `MUUNDO_RSS_AMPLIFICATION` (default 160) the factor; a budget too
small to fit the fixed buffers plus one meaningful analysis is a **start-up
failure**, not a server that admits requests it cannot serve.

A queued call is validated and converted to a small typed job before it takes a
queue slot: a malformed call is refused at once, and a waiting job retains only
its parsed arguments (a path, a few language names, booleans, one integer) — not
the raw JSON argument tree. Those pending bytes are admitted against their own
aggregate budget and counted inside the ceiling above, so a burst of queued
requests cannot grow memory past it. Request frames are capped at 64 KiB, which
is already far more than any valid call needs.

## Client SDKs

Thin HTTP clients for the analysis server, one per language, live
under `sdks/`. Each wraps all seven endpoints, sends the `X-API-Key` header, and raises a typed error carrying the
server's stable `reason` code; the report comes back as parsed JSON, versioned by
its `version` field. Hand-written SDKs ship for **Python, TypeScript/JavaScript,
Rust, Go, C# and Java**, and one scenario run against a live server
(`sdks/conformance/run.sh`) checks all six; Kotlin on the JVM uses the Java SDK directly, and any
other language (C, C++, Ada, …) generates from `sdks/openapi.yaml`, which is the
single source of truth for the API. Full contract, per-language usage and the
codegen commands are in `sdks/README.md`.

## Building

```sh
cargo build --release --workspace   # muundo, muundo-server, muundo-mcp
cd python && maturin build --release
```

The tests run in the ordinary (debug) profile, as CI runs them:

```sh
cargo test --workspace -j 2               # everything
cargo test -p muundo-core --test suite    # the engine's integration tests
cargo test -p muundo-core --test suite verify   # those whose name holds `verify`
```

`core/tests/suite/` and `cli/tests/suite/` are ONE test binary each, a module
per former file: cargo links every file of `tests/` into an executable of its
own, each a full copy of the engine and its grammars, and 130 of them made a
change to the engine cost 30 minutes of linking. A new test goes in as a
module. Three stay files of their own, because they need a process to
themselves: `core/tests/config_budget_counter.rs` reads a process-wide
counter, `core/tests/language_server.rs` drives real language servers under
deadlines that load can miss, and `cli/tests/exit_codes.rs` times runs.

## Layout

```
muundo/
├── core/      # muundo-core — the parser, graph, metrics
├── cli/       # muundo-cli  — provides the `muundo` binary
├── server/    # muundo-server — the HTTP API
├── mcp/       # muundo-mcp — the MCP server (stdio)
├── python/    # the PyO3 module
├── docs/      # everything published; the site is built from here
└── tests/
```

## Licence

Apache-2.0.
