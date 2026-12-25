#!/usr/bin/env python3
"""Are the Rust call edges right? The compiler is the oracle, by POSITION.

`rustc --emit=llvm-ir -C debuginfo=2` prints every function it compiled with
the file and line it was written on, and every call with the line it was made
from. That is the whole answer, and it needs no names: a call at
`src/error.rs:150` reaching a function defined at `src/wrapper.rs:45` is a fact
both sides can state.

**Why not names.** The first version of this matched rustc's demangled paths
against muundo's qualified names and agreed on 4 edges out of 147. Rust's
mangling elides the module of an inherent impl, monomorphisation compiles a
generic under the DEFINING crate's path, and `<Vec<T> as IntoIterator>::next`
is a spelling nothing in a code graph carries. None of that is muundo being
wrong; all of it is two vocabularies that do not meet. File and line meet.

# What each class of call expects of muundo

| in the IR | what muundo should say |
|---|---|
| a call reaching a function written in THIS crate | `in_tree`, at that file and line |
| a call reaching anything else | `outside` |
| a call through a register | `undetermined` |

`outside` answered as `undetermined` is counted apart, not as an error: it is
the documented "no evidence either way", and a method call on a receiver whose
type is not tracked says nothing about where it lands.

# What it cannot see, and says so

* **Inlined calls.** A `!DILocation` carrying `inlinedAt` is a call the source
  does not write at that line. Skipped.
* **Desugared calls.** `let error = (*next)?;` compiles to a call and writes
  none: `?`, `for`, operator traits and drop glue all do. A call site whose
  source line writes no `name(` at all is counted as `desugared`, the same way
  the Python corpus counts `raise A`'s constructor.
* **Foreign generics instantiated here.** `<String>::replace_range` is compiled
  into this object because a generic was used; muundo has never seen it. A
  caller written outside the crate is skipped.
* **Monomorphisation.** One source function becomes many in the IR, all at one
  file and line, so the position collapses them back.
* **What rustc never compiled.** A generic nobody instantiates is not in the
  object at all, and neither is a `#[cfg]`-ed branch. muundo reads the text and
  sees those calls; they are counted as `not_compiled`, not as inventions. On
  `anyhow` that is most of the call sites.

Usage:
    scripts/corpus_rust.py <crate-dir> [--bin PATH] [--target-dir DIR]
"""

import argparse
import collections
import json
import os
import re
import subprocess
import sys

DEFINE = re.compile(r"^define\b[^@]*@([A-Za-z_$.][\w$.]*)\(.*?!dbg !(\d+)", re.M)
DECLARE = re.compile(r"^declare\b[^@]*@([A-Za-z_$.][\w$.]*)", re.M)
# AN `invoke` PUTS ITS `!dbg` ON THE NEXT LINE, after `to label … unwind
# label …`. `.*?` does not cross a newline, so every call that can throw was
# invisible to this oracle — which in ordinary C++ is most of them, and in
# Rust is every call inside a function that can panic. The optional group is
# that landing pad and nothing else.
LANDING = r"(?:[^\n]*\n[ \t]*to label[^\n]*?)?"
CALL = re.compile(
    r"\b(?:call|invoke)\b[^@\n]*@([A-Za-z_$.][\w$.]*)\(" + LANDING + r"[^\n]*?!dbg !(\d+)"
)
INDIRECT = re.compile(
    r"\b(?:call|invoke)\b\s+[^@\n]*?%[\w.]+\(" + LANDING + r"[^\n]*?!dbg !(\d+)"
)
DI_FILE = re.compile(r'^!(\d+) = !DIFile\(filename: "([^"]*)", directory: "([^"]*)"', re.M)
DI_SUB = re.compile(r"^!(\d+) = (?:distinct )?!DISubprogram\(.*?file: !(\d+), line: (\d+)", re.M)
DI_LOC = re.compile(
    r"^!(\d+) = !DILocation\(line: (\d+), column: \d+, scope: !(\d+)(, inlinedAt:)?", re.M
)
# `) : member_(arg)` — a C++ constructor's initialiser list.
CTOR_INIT = re.compile(r"\)\s*:\s*\w+\s*[\(\{]")
# `pub(crate)`, `pub(super)`, `pub(in path)` — a visibility, not a call.
VISIBILITY = re.compile(r"\bpub\s*\([^)]*\)")
# `macro_rules! name {` — the start of a TEMPLATE.
MACRO_RULES = re.compile(r"^\s*macro_rules!\s+\w+\s*\{")
DI_BLOCK = re.compile(
    r"^!(\d+) = (?:distinct )?!DILexicalBlock(?:File)?\(scope: !(\d+)(?:, file: !(\d+))?", re.M
)


def run(args, cwd=None, env=None):
    """A command, its output, and a failure that names the command."""
    done = subprocess.run(args, capture_output=True, text=True, cwd=cwd, env=env)
    if done.returncode != 0:
        raise RuntimeError(f"{args[0]} exited {done.returncode}: {done.stderr[-400:]}")
    return done.stdout


def emit_ir(crate, target_dir, package=None):
    """Build the crate to LLVM IR with debug info, and return the `.ll` path.

    `cargo rustc` builds ONE package, so a workspace needs `--package` to reach
    the member that holds the code — clap's root crate is a façade and emits
    almost nothing of its own.
    """
    env = dict(os.environ, CARGO_TARGET_DIR=target_dir)
    run(
        ["cargo", "rustc"] + (["-p", package] if package else []) +
        # NO LLVM PASS AT ALL. `#[inline(always)]` is honoured at opt-level 0
        # too, and a call inlined away left its line holding only `?`'s
        # `branch`, judged `outside`: similar marks its hooks so, and every
        # `d.equal(…)` read as a wrong answer. The IR rustc hands LLVM keeps
        # every call the source writes.
        ["--lib", "--", "--emit=llvm-ir", "-C", "opt-level=0", "-C", "debuginfo=2",
         "-C", "no-prepopulate-passes"],
        cwd=crate,
        env=env,
    )
    deps = os.path.join(target_dir, "debug", "deps")
    files = [os.path.join(deps, f) for f in os.listdir(deps) if f.endswith(".ll")]
    if not files:
        raise RuntimeError("cargo emitted no .ll file")
    # THE NEWEST FILE IS NOT THE RIGHT ONE in a workspace: several crates emit
    # IR and whichever finished last wins. Take the object that carries the
    # most functions written under this tree.
    return max(files, key=lambda path: in_tree_subprograms(path, crate))


def in_tree_subprograms(path, crate):
    """How many functions this object defines that were written under `crate`."""
    with open(path, encoding="utf-8", errors="replace") as handle:
        ir = handle.read()
    subprograms, _ = debug_tables(ir, crate)
    return sum(1 for value in subprograms.values() if value is not None)


def debug_tables(ir, crate):
    """Where each function was WRITTEN, and where each call was MADE.

    Returns `(by_subprogram, by_location)`. A subprogram maps to `(path, line)`
    with `path` relative to the crate when the file is inside it and `None`
    when it is not — a foreign generic instantiated here. A location maps to
    its line, or to `None` when it carries `inlinedAt`, since the source does
    not write that call at that line.
    """
    files = {}
    for mid, name, directory in DI_FILE.findall(ir):
        # rustc appends `/@/<hash>` to the unit's own file. It is not a path.
        files[mid] = (directory, name.split("/@/")[0])
    subprograms = {}
    for mid, file_id, line in DI_SUB.findall(ir):
        directory, name = files.get(file_id, ("", ""))
        # RELATIVE TO THE TREE, computed rather than taken as written. rustc
        # writes the path relative to the crate directory and clang writes it
        # absolute or relative to wherever it was invoked; keeping the string
        # verbatim made every C++ site key on a path muundo never uses, and
        # 1 819 call sites agreed on none.
        full = os.path.normpath(os.path.join(directory, name))
        inside = full.startswith(crate + os.sep)
        subprograms[mid] = ((os.path.relpath(full, crate), int(line)) if inside else None)
    blocks = {mid: (scope, file_id) for mid, scope, file_id in DI_BLOCK.findall(ir)}
    # The same tree-relative spelling the subprograms got: a lexical block names
    # its own file for a macro expansion, and the raw one is absolute in clang.
    relative = {}
    for mid, (directory, name) in files.items():
        full = os.path.normpath(os.path.join(directory, name))
        relative[mid] = os.path.relpath(full, crate) if full.startswith(crate + os.sep) else None
    locations = {}
    for mid, line, scope, inlined in DI_LOC.findall(ir):
        locations[mid] = None if inlined else (int(line), owner(scope, blocks, relative, subprograms))
    return subprograms, locations


def owner(scope, blocks, files, subprograms):
    """The file a location belongs to, walking its lexical scopes outward.

    A MACRO EXPANSION carries its own file on the lexical block, and taking the
    enclosing function's file instead produced sites like `action.rs:2626` in a
    file six hundred lines long. The innermost scope that names a file wins;
    the subprogram is the fallback.
    """
    seen = 0
    while scope in blocks and seen < 64:
        parent, file_id = blocks[scope]
        if file_id and files.get(file_id):
            return files[file_id]
        scope, seen = parent, seen + 1
    found = subprograms.get(scope)
    return found[0] if found else None


def defined_subprograms(ir, crate):
    """`{symbol: (file, line)}` for every function this module DEFINES.

    One C++ translation unit compiles alone, so a call into another `.cc` is a
    `declare` here and looks external — which is what made every cross-unit
    call in a real C++ project read as leaving the tree. The tree is all of its
    units; this is how the caller gathers them.
    """
    subprograms, _ = debug_tables(ir, crate)
    defined = {symbol: dbg for symbol, dbg in DEFINE.findall(ir)}
    return {
        symbol: subprograms[dbg]
        for symbol, dbg in defined.items()
        if subprograms.get(dbg) is not None
    }


def oracle_edges(ir, crate, elsewhere=None, callees=None):
    """What the compiler says: `{(file, line): {targets}}` for the calls it
    compiled.

    A target is `("in_tree", file, line)`, `("outside",)` or
    `("undetermined",)`. Keyed by the CALL SITE, which is what muundo also
    records, so no name has to be matched.

    `elsewhere` is what the tree's OTHER units define, for a language that
    compiles one file at a time. `callees`, when given, is filled with the
    symbol each target was reached through, `{site: {target: {symbol}}}`.

    **A call into another crate of the same workspace is `undetermined`, not
    `outside`.** rustc compiles ONE package; `clap_builder` calling
    `clap_lex::RawArgs::new` sees an external symbol and no body, and this
    oracle used to read that as "left the tree" — yet `clap_lex/src/lib.rs`
    is in the tree, and muundo naming the declaration there was counted a
    false edge, 30 times on clap. The compiler cannot place such a call and
    the tree can, so the site is not judged.
    """
    subprograms, locations = debug_tables(ir, crate)
    defined = {symbol: dbg for symbol, dbg in DEFINE.findall(ir)}
    workspace = workspace_crates(crate)
    # The crate this module IS — the one whose directory holds most of the
    # functions it defines with a body written here (by symbol, `core` wins:
    # every generic of the standard library is compiled into the module). A
    # call it cannot place is still set aside, but its directory is no
    # sibling's.
    own = collections.Counter(
        name
        for dbg in defined.values()
        if subprograms.get(dbg)
        for name, where in workspace.items()
        if where and subprograms[dbg][0].startswith(where)
    ).most_common(1)
    if own:
        workspace = {**workspace, own[0][0]: ""}
    sites = {}
    for body in ir.split("\ndefine ")[1:]:
        head, _, rest = body.partition("\n")
        caller = re.match(r"[^@]*@([A-Za-z_$.][\w$.]*)", head)
        if caller is None or subprograms.get(defined.get(caller.group(1))) is None:
            continue  # a function this crate did not write
        block = rest.split("\n}")[0]
        collect_calls(block, subprograms, locations, defined, sites, elsewhere or {}, workspace,
                      callees)
    return below_the_attributes(sites, read_sources(crate, sites))


def workspace_crates(crate):
    """The crate names every `Cargo.toml` under the tree declares, spelled as
    a symbol spells them (`clap_lex`, not `clap-lex`), each with the directory
    it sits in, relative to the tree and ending in `/` (`""` for the root)."""
    names = {}
    for root, dirs, files in os.walk(crate):
        dirs[:] = [d for d in dirs if d not in ("target", "target-ir", ".git")]
        if "Cargo.toml" not in files:
            continue
        with open(os.path.join(root, "Cargo.toml"), encoding="utf-8", errors="replace") as fh:
            text = fh.read()
        for section, body in re.findall(r"^\[(package|lib)\]\n(.*?)(?=^\[|\Z)", text, re.M | re.S):
            found = re.search(r'^name\s*=\s*"([^"]+)"', body, re.M)
            if found:
                where = os.path.relpath(root, crate)
                names[found.group(1).replace("-", "_")] = "" if where == "." else where + "/"
    return names


CRATE_ROOT = re.compile(r"C(?:s[A-Za-z0-9]+_)?(\d+)([A-Za-z_][A-Za-z0-9_]*)")


def crate_of(symbol):
    """The crate a mangled symbol's path starts in: `clap_lex` of
    `_RNvMCs11YjcoaHbUt_8clap_lexNtB2_7RawArgs4next`, and of the legacy
    `_ZN8clap_lex7RawArgs4next17h…E`. `None` where the spelling says none."""
    if symbol.startswith("_R"):
        found = CRATE_ROOT.search(symbol)
        if found:
            return found.group(2)[: int(found.group(1))]
        return None
    found = re.match(r"_ZN(\d+)([A-Za-z_][A-Za-z0-9_]*)", symbol)
    if found:
        return found.group(2)[: int(found.group(1))]
    return None


def collect_calls(block, subprograms, locations, defined, sites, elsewhere=None, workspace=(),
                  callees=None):
    """Add every call one function body makes, keyed by its source position."""
    for callee, dbg in CALL.findall(block):
        if callee.startswith(("llvm.", "rust_eh_")):
            continue
        target = subprograms.get(defined.get(callee)) or (elsewhere or {}).get(callee)
        if target:
            kind = ("in_tree", target[0], target[1])
        elif crate_of(callee) in workspace:
            # The sibling's DIRECTORY rides along, so the comparison can set
            # aside muundo's answer for this call with it — see `compare`.
            kind = ("undetermined", workspace[crate_of(callee)])
        else:
            kind = ("outside",)
        add_site(sites, locations.get(dbg), kind)
        note_the_callee(callees, locations.get(dbg), kind, callee)
    for dbg in INDIRECT.findall(block):
        add_site(sites, locations.get(dbg), ("undetermined",))


def note_the_callee(callees, where, kind, callee):
    """Keep the symbol a target was reached through, when asked to."""
    if callees is not None and where and where[1]:
        callees.setdefault((where[1], where[0]), {}).setdefault(kind, set()).add(callee)


def add_site(sites, where, kind):
    """Record one answer at one source position, when the debug info gave one."""
    if where and where[1]:
        sites.setdefault((where[1], where[0]), set()).add(kind)


def trait_overrides(callees, report, crates):
    """`{"file:line": [[ran, [declared]]]}`, the run oracles' `overrides`
    shape, for every in-tree call the IR reached in a TRAIT IMPL: the impl
    that ran, and the trait method it implements.

    `similar`'s `d.finish()` on a `D: DiffHook` compiles once per hook, each
    a call to `<Capture as DiffHook>::finish`, `<Replace<D> as
    DiffHook>::finish`…; the source decides only `DiffHook::finish`, and
    muundo names that. The SYMBOL says which trait (`rust_symbols`), so the
    harness accepts the trait's declaration as the same call, as
    `corpus_python.as_declared` accepts the method an override overrides.
    `crates` are the tree's own: a trait of `core` is never matched to a
    declaration of the tree that shares its name.
    """
    import rust_symbols
    symbols = {s for by_target in callees.values() for found in by_target.values() for s in found}
    implemented = rust_symbols.trait_methods(symbols)
    declared = trait_method_declarations(report)
    found = {}
    for (path, line), by_target in callees.items():
        for target, through in by_target.items():
            if target[0] != "in_tree":
                continue
            below = {declared.get(the_trait_method(implemented.get(s), crates)) for s in through}
            below.discard(None)
            if below:
                found.setdefault(f"{path}:{line}", []).append(
                    [list(target[1:3]), sorted(map(list, below))])
    return found


def the_trait_method(implemented, crates):
    """`(module path, trait, method)` of a symbol's trait method, when the
    trait is one of the tree's crates; `None` otherwise."""
    if implemented is None:
        return None
    trait, method = implemented
    if len(trait) < 2 or trait[0] not in crates:
        return None
    return (tuple(trait[1:-1]), trait[-1], method)


def trait_method_declarations(report):
    """`{(module path, trait, method): (file, line)}` for every method a trait
    of muundo's report declares, by the module its file is (`src/algorithms/
    hook.rs` is `algorithms::hook`) and, where the trait's name is unique in
    the tree, under `("*", trait, method)` too — so a trait declared in an
    inline `mod`, whose module no file spells, is still found.
    """
    traits = [e for e in report["entities"] if e.get("type") == "trait"]
    members = collections.defaultdict(list)
    for e in report["entities"]:
        if e.get("type") in ("method", "function"):
            owner, _, method = e["qualified_name"].rpartition("::")
            members[owner].append((method, (e["file_path"], e["line_number"])))
    names = collections.Counter(e["name"] for e in traits)
    found = {}
    for trait in traits:
        for method, where in members.get(trait["qualified_name"], ()):
            found[(module_of(trait["file_path"]), trait["name"], method)] = where
            if names[trait["name"]] == 1:
                found[("*", trait["name"], method)] = where
    return UniqueTraitLookup(found)


class UniqueTraitLookup(dict):
    """The declarations by module, falling back to a trait name the tree
    declares once: a `get` that tries `(module, trait, method)`, then
    `("*", trait, method)`."""

    def get(self, key, default=None):
        """The declaration a symbol's trait method names, or `default`."""
        if key is None:
            return default
        found = super().get(key)
        return found if found is not None else super().get(("*",) + key[1:], default)


def module_of(path):
    """The module a source file is: `("algorithms", "hook")` for
    `src/algorithms/hook.rs`, `()` for `src/lib.rs`, the part after the last
    `src/` of a workspace member's path."""
    rest = path.rsplit("src/", 1)[-1]
    parts = rest[:-3].split("/") if rest.endswith(".rs") else rest.split("/")
    if parts and parts[-1] in ("mod", "lib", "main"):
        parts = parts[:-1]
    return tuple(parts)


def declaration_spans(report):
    """The lines a TYPE declaration covers, per file.

    `Equals(OsStr),` inside an enum is a variant, not a call, and a derive
    writes code against each one — which debug info files on the variant's own
    line. muundo's own entity spans say where those bodies are.
    """
    covered = {}
    for entity in report["entities"]:
        if entity.get("type") not in ("struct", "enum", "union"):
            continue
        end = entity.get("end_line") or entity["line_number"]
        covered.setdefault(entity["file_path"], set()).update(
            range(entity["line_number"], end + 1)
        )
    return covered


def muundo_report(binary, root, lsp=None):
    """Run muundo once and hand back its report.

    Split out so a caller measuring EVERY rule family does not pay for twelve
    analyses of the same tree.
    """
    extra = ["--lsp", lsp, "--lsp-budget", "20000"] if lsp else []
    return json.loads(
        run([binary, "analyze", "--root", root, "--output", "compact"] + extra)
    )["data"]


def muundo_answer(binary, root, lsp=None, by_name=False, only=None, report=None,
                  parameters_are_declarations=False, aliases=None):
    """What muundo says, keyed the same way: `{(file, line): {targets}}`.

    `by_name` puts the callee's own leaf in the key as well, for an oracle that
    reads the source rather than debug info and can therefore say which call on
    a line it is talking about. See `corpus_ts.oracle_edges`.

    A qualified name can designate SEVERAL declarations — `StyledStr::from` is
    one name over three `impl From<…>` blocks — so a name maps to a set of
    positions, and an edge naming it offers all of them. Keeping one was this
    harness picking arbitrarily and then calling muundo wrong when the compiler
    picked another.

    `only` keeps the answers of ONE rule family (`placed_by`) and turns every
    other placement into `undetermined`, so a family's own precision can be
    measured. Turning them into nothing instead would make the site look like a
    call neither side saw, which is a different bucket.

    `parameters_are_declarations` reads a `parameter` resolution as the in-tree
    position of that parameter, for an oracle that names one: the TypeScript
    checker resolves `onChange()` to the parameter's own declaration. Every
    other oracle names the code that runs, and there the answer stays declined.

    `aliases`, when given, is filled with `{key: {class_answer: constructor}}`:
    the class span offered beside a constructor is one answer under two
    spellings, and precision counts it once — see `judge_answers`.
    """
    if report is None:
        report = muundo_report(binary, root, lsp)
    declarations = declaration_spans(report)
    # A SPAN, not a line. The compiler names the line the function's NAME is on
    # and muundo names where the declaration STARTS — five lines earlier for a
    # `template <typename T>` header, ten for a documented one. Comparing the
    # two numbers counted the same function as a wrong target 120 times on fmt.
    where = {}
    for entity in report["entities"]:
        where.setdefault(entity["qualified_name"], set()).add(
            (
                entity["file_path"],
                entity["line_number"],
                entity.get("end_line") or entity["line_number"],
            )
        )
    classes = spans_by_name(report)
    sites = {}
    for edge in report["call_edges"]:
        key = (edge["file_path"], edge["line_number"])
        if by_name:
            # THE TOKEN THE SOURCE WROTE, which is what the other side keys on.
            # A call resolved through an import names a declaration spelled
            # differently — `express()` reaches `createApplication` — and keying
            # on the resolved name dropped 654 of express's calls out of the
            # comparison altogether, on BOTH sides, which reads as a score going
            # up because the population shrank.
            wrote = edge.get("wrote") or edge["callee"]
            key += (wrote.split("::")[-1].split(".")[-1],)
        for answer in answers_of(edge, where, only, parameters_are_declarations):
            offer(sites.setdefault(key, set()), answer, edge["callee"], classes,
                  {} if aliases is None else aliases.setdefault(key, {}))
    return sites, declarations


def offer(answers, answer, callee, classes, aliases):
    """Add one answer to a site's, and the class a constructor answers for."""
    answers.add(answer)
    if answer[0] != "in_tree":
        return
    owner = class_of_the_constructor(callee, classes)
    if owner is not None:
        answers.add(("in_tree",) + owner)
        aliases[("in_tree",) + owner] = answer


def spans_by_name(report):
    """Every entity's `(file, start, end)` under its qualified name."""
    return {
        entity["qualified_name"]: (
            entity["file_path"],
            entity["line_number"],
            entity.get("end_line") or entity["line_number"],
        )
        for entity in report["entities"]
    }


def class_of_the_constructor(callee, classes):
    """The span of the class a constructor's qualified name sits in, or None.

    A CONSTRUCTOR ANSWERS FOR ITS CLASS: javac names the class for `new X()`
    and muundo names the constructor where the class declares one, under
    `…::X::X`; the two are one declaration under two conventions.
    """
    parts = callee.split("::")
    if len(parts) < 3 or parts[-1] != parts[-2]:
        return None
    return classes.get("::".join(parts[:-1]))


def answers_of(edge, where, only, parameters_are_declarations=False):
    """What one edge offers: its target's spans, or the class it was given."""
    if only is not None and edge.get("placed_by") not in only:
        return [("undetermined",)]
    resolution = edge.get("resolution") or "unclassified"
    if resolution in ("parameter", "local"):
        return a_parameter_as_an_answer(edge, parameters_are_declarations)
    places = where.get(edge["callee"]) if resolution == "in_tree" else None
    if not places:
        return [(resolution,)]
    # A QUALIFIED NAME IS NOT AN OVERLOAD ID, and offering every declaration let
    # the oracle pick the right one on the engine's behalf — credit for precision
    # the engine does not have. So it is not offered.
    #
    # It is not `undetermined` either: the answer names the right type and the
    # right method and leaves only the overload open, which is a different thing
    # from saying nothing. Its own marker, counted apart, so the number says how
    # much of the gap is that — on Newtonsoft.Json it is most of it.
    if len(places) != 1:
        places = the_named_overload(edge, places)
    if len(places) != 1:
        return [("overload_unnamed",)]
    return [("in_tree", path, start, end) for path, start, end in places]


def a_parameter_as_an_answer(edge, parameters_are_declarations):
    """A `parameter` or `local` resolution: the binding's own line where the
    oracle names one, and a declined answer everywhere else."""
    line = edge.get("declaration_line")
    if parameters_are_declarations and line is not None:
        return [("in_tree", edge["file_path"], line, line)]
    return [(edge.get("resolution"),)]


def the_named_overload(edge, places):
    """The one place `declaration_line` names, where the edge names one.

    `declaration_line` is set where what the call passes fits exactly one
    overload, and it is the engine's claim, judged like any other.
    """
    line = edge.get("declaration_line")
    if line is None:
        return places
    return [p for p in places if p[1] <= line <= p[2]]


def below_the_attributes(oracle, source):
    """A derived impl's declaration line, moved to the item it decorates.

    rustc files `Clone::clone` for `#[derive(Clone)] pub struct Id` on the
    ATTRIBUTE's line, where no declaration starts; the struct the derive writes
    code for begins on the first line below the attributes and doc comments.
    The position is NORMALISED, not removed: the expectation stays, where
    muundo can name the struct.
    """
    moved = {}
    for site, wanted in oracle.items():
        here = set()
        for target in wanted:
            if target[0] == "in_tree":
                lines = source.get(target[1]) or []
                line = target[2]
                while 0 < line <= len(lines) and lines[line - 1].lstrip().startswith(("#[", "///", "//!")):
                    line += 1
                target = (target[0], target[1], line)
            here.add(target)
        moved[site] = here
    return moved


def in_range(source, site):
    """Is this site a line the file actually has?

    Debug info sometimes attributes a call to a line past the end of the file
    it names — `action.rs:2626` in a file 461 lines long. Whatever produces
    that, it is not a place muundo can have seen a call.
    """
    lines = source.get(site[0])
    return lines is not None and 0 < site[1] <= len(lines)


def compare(oracle, said, source, declarations, named_at=None, aliases=None, blind=None,
            also=None):
    """Line up the two answers, call site by call site.

    Each judged site is read twice: its EXPECTATIONS, for coverage
    (`judge_site`), and its ANSWERS, for precision (`judge_answers`).
    `aliases` is what `muundo_answer` filled; `blind(site, spellings)` says
    whether an answer is one the oracle cannot see by construction; `also`
    is `{site: {targets}}`, the other spellings a harness already accepts for
    a call that ran there — the declarations an override that ran overrides.
    """
    names = (
        "agreed", "honest", "desugared", "partial", "wrong_class",
        "wrong_target", "missing", "not_compiled", "oracle_unknown", "ambiguous",
        "not_written", "answer_confirmed", "answer_unconfirmed", "answer_oracle_blind",
    )
    found = {k: [] for k in names}
    # Protocol v2 measures the oracle's observed targets. Never remove an
    # expectation using the engine's declarations or whether it emitted an edge:
    # that made structs, aliases and blind misses disappear as the engine changed.
    for site, wanted in sorted(oracle.items()):
        unknown = {t for t in wanted if t[0] in
                   {"unknown", "undetermined", "unresolved", "unclassified"}}
        if unknown:
            found["oracle_unknown"].append((site, sorted(unknown)))
        known = wanted - unknown
        if known:
            mine = set_aside(said.get(site), unknown, known)
            judge_site(site, known, mine, source, found)
            accepted = known | set((also or {}).get(site, ()))
            judge_answers(site, accepted, mine, (aliases or {}).get(site, {}), blind, found)
    for site in sorted(set(said) - set(oracle)):
        found["not_compiled"].append((site, sorted(said[site])))
    return found


def answer_units(mine, aliases):
    """muundo's in-tree answers at one site, one unit per target it placed:
    `[(answer, spellings)]`.

    A CONSTRUCTOR AND ITS CLASS ARE ONE ANSWER. `muundo_answer` offers the
    class span beside `…::X::X` because javac names the class for `new X()`
    and Roslyn the constructor; counted apart, every `new` would put one
    spelling against precision whichever convention the oracle has. The
    class spelling is folded into the constructor it was offered for.
    """
    placed = sorted(a for a in set(mine or ()) if a[0] == "in_tree")
    folded = {alias for alias, owner in aliases.items() if owner in placed and alias != owner}
    return [
        (a, {a} | {alias for alias, owner in aliases.items() if owner == a})
        for a in placed if a not in folded
    ]


def blind_to_aggregates(report):
    """`blind(site, spellings)` for a Rust crate: does the answer name a
    struct, an enum or a union?

    rustc builds one as an AGGREGATE, not a call: `Properties(Box::new(p))`
    on regex's `hir/mod.rs:2391` compiles to `Box::new` and a store, and
    no `call` names the tuple struct, at any optimisation level. muundo
    naming `Properties` there names a construction this oracle cannot see
    by construction, so it is counted apart, never against precision.
    """
    built = {(e["file_path"], e["line_number"], e.get("end_line") or e["line_number"])
             for e in report["entities"] if e.get("type") in ("struct", "enum", "union")}
    return lambda site, spellings: any(tuple(s[1:4]) in built for s in spellings)


def judge_answers(site, known, mine, aliases, blind, found):
    """File every in-tree target muundo placed at one judged site.

    CONFIRMED where one of its spellings covers a target the oracle saw at the
    site, whichever of them the expectation pairing used. PHP-Parser's
    `ParserAbstract.php:355` doctored to offer all 963 reduce closures counts
    one unconfirmed answer per closure the run did not execute there, where
    v2's leftover pairing called the site `ambiguous` and counted none.
    """
    if mine is None:
        return
    in_tree = [t for t in known if t[0] == "in_tree"]
    for answer, spellings in answer_units(mine, aliases):
        if any(covers(s, t) for s in spellings for t in in_tree):
            found["answer_confirmed"].append((site, answer))
        elif blind is not None and blind(site, spellings):
            found["answer_oracle_blind"].append((site, answer))
        else:
            found["answer_unconfirmed"].append((site, answer))


def set_aside(mine, unknown, known):
    """muundo's answers at a site, less the ones for the calls the oracle could
    not place, read as declined.

    A call into a SIBLING CRATE is not judged: rustc compiles one package and
    sees no body there. But a line can hold it beside calls the compiler does
    see — `for v in raw_args.remaining(&mut cursor)` calls `clap_lex`'s
    `remaining`, and then `next` from `core` — and muundo's answer for
    `remaining`, in `clap_lex/`, was paired with `next` and counted a false
    edge. An answer landing in the sibling's directory, and matching nothing
    the compiler did see there, is the answer to the target set aside; it
    stands as a call muundo did not place, which is what it was before muundo
    could place it.
    """
    if not mine:
        return mine
    siblings = tuple(t[1] for t in unknown if t[0] == "undetermined" and len(t) > 1 and t[1])
    if not siblings:
        return mine
    def aside(a):
        """Is this answer the one for a call set aside?"""
        return (
            a[0] == "in_tree"
            and len(a) > 1
            and a[1].startswith(siblings)
            and not any(covers(a, t) for t in known)
        )

    return [("undetermined",) if aside(a) else a for a in mine]


def what_the_source_wrote(site, wanted, source, named_at, found):
    """The expectations whose target the call's own line NAMES.

    **OUT OF USE since protocol v2, and kept for the reasoning.** `named_at` came
    from muundo's OWN report, so the set of excluded expectations moved as the
    engine changed — which is the one thing a denominator must never do. The
    phenomenon below is real and the numbers are a LOWER bound without it; an
    engine-independent version would ask the ORACLE for the target's name instead
    of asking muundo which names it recorded at that position. Nothing calls this.

    A compiler calls what the author did not write. `Status::Corruption("msg")`
    takes a `const Slice&`, so passing a string builds a `Slice` — and clang
    records a call to `Slice::Slice` on a line that writes `Slice` nowhere. The
    same shape is a Rust `#[derive]` and a C++ copy constructor: real calls in
    the binary, and no call any reader of that line could point at.

    muundo reads source. An answer it cannot see in the source is not a miss,
    and counting it as one measures the distance between two definitions rather
    than anything about the engine. They are counted apart, under `not_written`,
    so the number that was excluded is on the record beside the score.

    ONLY A CONSTRUCTOR OR A TYPE is excluded, and only where the line does not
    name it. That is the whole phenomenon: a temporary built to convert an
    argument, a copy, a destructor. Anything else stays judged — `express()`
    reaching a declaration called `createApplication` is a renaming import doing
    its job, and an earlier version of this rule dropped 655 of express's calls
    for it, which is the same blind spot as keying a site on the resolved name.
    """
    if named_at is None:
        return wanted
    line = source_line(source, site)
    if line is None:
        return wanted
    written, dropped = set(), []
    for target in wanted:
        if names_in_the_line(target, line, named_at):
            written.add(target)
        else:
            dropped.append(target)
    if dropped:
        found["not_written"].append((site, sorted(dropped)))
    return written


def names_in_the_line(target, line, named_at):
    """Should this expectation be judged against the call's own line?"""
    if not isinstance(target, (list, tuple)) or target[0] != "in_tree":
        return True
    declared = [
        (name, built)
        for start, end, name, built in named_at.get(target[1], ())
        if start <= target[2] <= end
    ]
    if not declared or not all(built for _, built in declared):
        return True  # not a constructor or a type: judged as before
    return any(re.search(rf"\b{re.escape(name)}\b", line) for name, _ in declared)


def source_line(source, site):
    """The text of a call's own line, or `None` where the file was not read."""
    lines = source.get(site[0])
    if not lines or site[1] > len(lines):
        return None
    return lines[site[1] - 1]


BUILDS_A_VALUE = {
    "class", "struct", "interface", "enum", "union", "record", "type_alias", "type",
}


def names_by_position(report):
    """`{file: [(start, end, name, builds)]}` for every declaration muundo found.

    The declaration a compiler names is looked up by POSITION, and this adds the
    two things the position does not carry: what it is called, and whether it is
    a type or one of its constructors — the only kind an expectation is excluded
    for.
    """
    found = {}
    for entity in report["entities"]:
        segments = entity["qualified_name"].split("::")
        constructor = len(segments) > 2 and entity["name"] == segments[-2]
        found.setdefault(entity["file_path"], []).append(
            (
                entity["line_number"],
                entity.get("end_line") or entity["line_number"],
                entity["name"],
                constructor or entity.get("type") in BUILDS_A_VALUE,
            )
        )
    return found


def out_of_scope(site, source, templates, declarations):
    """Is this a site neither side should be judged on?

    A line past the end of its file, a `macro_rules!` template whose expansion
    the compiler files under the template, or a struct or enum BODY, where a
    derive writes code that debug info files on a field's line.
    """
    return (
        not in_range(source, site)
        or site[1] in templates.get(site[0], ())
        or site[1] in declarations.get(site[0], ())
    )


def judge_site(site, wanted, mine, source, found):
    """One site: matched, or filed under why it could not be."""
    if wanted == {("unknown",)}:
        # The oracle has NO OPINION — the TypeScript checker could not resolve
        # the call. Scoring muundo against that would count an evidence-backed
        # `outside`, read off an import, as a wrong answer.
        found["oracle_unknown"].append((site, sorted(wanted)))
        return
    if mine is None:
        found["missing"].append((site, sorted(wanted)))
        return
    match_site(site, wanted, set(mine), found)


def covers(answer, target):
    """Does one of muundo's answers name the declaration this target is in?

    A SPAN, not a line. The compiler names the line a function's NAME is on and
    muundo names where the declaration STARTS — five lines earlier for a
    `template <typename T>` header. Comparing the two numbers counted the same
    function as a wrong target 120 times on fmt.
    """
    if answer[0] != "in_tree" or target[0] != "in_tree":
        return answer == target
    # AN `in_tree` ANSWER WITH NO POSITION COVERS NOTHING. muundo can say a
    # call landed in the tree and name a callee this harness cannot place — a
    # qualified name no entity carries — and that is not an answer about a
    # position, so it matches no expectation about one.
    if len(answer) < 3:
        return False
    last = answer[3] if len(answer) > 3 else answer[2]
    # ANY PART OF A PARTIAL TYPE is the type: an oracle that knows the type is
    # written in several places lists them, under the one it reports.
    places = PARTS.get((target[1], target[2]), {(target[1], target[2])})
    return any(answer[1] == path and answer[2] <= line <= last for path, line in places)


# `(file, line)` of a type the oracle reported -> every `(file, line)` it is
# declared at, where it is declared at more than one: a C# `partial` type.
PARTS = {}


def match_site(site, wanted, mine, found):
    """Pair one site's two answers, and file whatever is left over.

    The two sets are MATCHED, not checked one against all: the compiler sees
    more calls per line than the source writes — `==` is a call, so is a
    `Deref` — and checking each expected target against the whole set counted
    those extras as muundo's errors.
    """
    taken, left_wanted = set(), []
    for target in sorted(wanted):
        hit = next((a for a in sorted(mine) if a not in taken and covers(a, target)), None)
        if hit is None:
            left_wanted.append(target)
        else:
            taken.add(hit)
            found["agreed"].append((site, target, sorted(mine)))
    file_leftovers(site, left_wanted, sorted(mine - taken), sorted(mine), found)


# What muundo says when it did NOT place a call. `overload_unnamed` is one of
# them: the answer reached the right type and the right method and left only the
# overload open, which is not a wrong answer and not a placement either.
DECLINED = ("undetermined", "unresolved", "overload_unnamed", "parameter", "local")


def all_unplaced(answers):
    """Did muundo decline to place every one of these?"""
    return all(a[0] in DECLINED for a in answers)


def undecidable(left_wanted, left_mine):
    """Do both sides disagree with themselves, so no rule but order pairs them?"""
    return bool(
        left_wanted
        and left_mine
        and (len(left_wanted) > 1 or len(left_mine) > 1)
        and not all_unplaced(left_mine)
    )



def file_leftovers(site, left_wanted, left_mine, whole, found):
    """What neither side matched: honest, a wrong target, a wrong class, or
    a call the compiler generated and the source did not write.

    UNDECIDABLE WHEN BOTH SIDES DISAGREE WITH THEMSELVES. A site is a file and
    a line, and a line can write several calls; where the leftovers on this
    side say two different things, no rule pairs them with the leftovers on
    the other except by order, and order is not evidence. `fmt`'s
    `chrono.h:184` has one unmatched compiler answer and three unmatched
    muundo ones, and which is which is exactly what this harness cannot see.
    They are counted apart, judged neither way — the harnesses that key on the
    name as well (TypeScript, Java, C#, Kotlin) never reach this.
    """
    if undecidable(left_wanted, left_mine):
        for target in left_wanted:
            found["ambiguous"].append((site, target, whole))
        return
    if left_mine and all_unplaced(left_mine):
        for target in left_wanted:
            found["honest"].append((site, target, whole))
        return
    for target in left_wanted:
        if not left_mine:
            found["partial"].append((site, target, whole))
            continue
        answer = left_mine.pop(0)
        found[leftover_bucket(answer, target)].append((site, target, [answer]))


def leftover_bucket(answer, target):
    """Which bucket one unmatched pair belongs to.

    `unresolved` says the same thing as `undetermined` here: muundo saw the
    call and did not place it, which is what honesty measures.
    """
    if answer[0] in DECLINED:
        return "honest"
    return "wrong_target" if answer[0] == target[0] else "wrong_class"


def writes_a_call(source, site):
    """Does the source line actually write a call?

    `(*next)?` and `for x in xs` compile to calls and write none. A line with
    no `name(` on it is the compiler's desugaring, not something muundo missed.
    """
    lines = source.get(site[0])
    if lines is None or not 0 < site[1] <= len(lines):
        return True  # unreadable: judged, rather than excused
    text = lines[site[1] - 1]
    # A C++ MEMBER-INITIALISER LIST: `formatbuf(buffer& b) : buffer_(b) {}`.
    # Each `member_(arg)` is a construction the compiler compiles as a call and
    # the source writes as an initialiser — 42 of fmt's 47 remaining sites.
    if CTOR_INIT.search(text):
        return False
    if text.lstrip().startswith("#["):
        return False  # an ATTRIBUTE: `#[derive(Clone)]` generates code, and
        # debug info files that code under the attribute's own line.
    # `pub(crate) id: Id,` is a FIELD, and `pub(` is not a call. A derive
    # writes code against each field, and debug info files it on the field's
    # line — 65 of clap's 87 remaining sites were that and nothing else.
    text = VISIBILITY.sub("", text)
    return re.search(r"\w\s*\(", after_any_signature(text)) is not None


def after_any_signature(line):
    """A source line with a `fn NAME(...)` declaration cut off its front.

    Debug info attributes a function's prologue to its signature line, so
    `fn next_back(&mut self) -> Option<Self::Item> {` appears to call
    something. Its only `name(` is the declaration's own. What is left after
    the opening brace is the body, and a one-liner keeps its real call.
    """
    head = re.match(
        r"^\s*(?:pub(?:\([^)]*\))?\s+)?"
        r"(?:default\s+|const\s+|async\s+|unsafe\s+|extern\s+\"[^\"]*\"\s+)*fn\s+\w+",
        line,
    )
    if head is None:
        return line
    brace = line.find("{")
    return line[brace + 1 :] if brace >= 0 else ""


def verdict(target, mine):
    """Which bucket one expected target falls into.

    `honest` covers a target muundo did not place while SAYING it could not:
    it has an `undetermined` edge at the same site. That is the documented
    meaning of the value, and it is what a method call on a receiver whose type
    is not tracked has to answer. A line holding two calls lands here too —
    muundo places one and declines the other, which is not a wrong target.
    """
    if target in mine:
        return "agreed"
    if ("undetermined",) in mine:
        return "honest"
    if any(m[0] == target[0] for m in mine):
        return "wrong_target"  # the right class, the wrong declaration
    return "wrong_class"


def template_lines(lines):
    """The line numbers a `macro_rules!` body covers, 1-based.

    Its body is a TEMPLATE. The compiler compiles each expansion and files it
    under the template's own line, so those sites are calls nobody made there —
    the same reason a `$`-carrying token tree is left alone on muundo's side.
    """
    covered, depth, inside = set(), 0, False
    for number, text in enumerate(lines, start=1):
        if not inside and MACRO_RULES.match(text):
            inside, depth = True, 0
        if not inside:
            continue
        covered.add(number)
        depth += text.count("{") - text.count("}")
        if depth <= 0:
            inside = False
    return covered


def read_sources(crate, oracle):
    """Every file the oracle names, as its lines."""
    source = {}
    for site in oracle:
        path = site[0]
        if path in source:
            continue
        try:
            with open(os.path.join(crate, path), encoding="utf-8", errors="replace") as h:
                source[path] = h.readlines()
        except OSError:
            source[path] = None
    return source


def main():
    """Measure one Rust crate against rustc and print the result as JSON."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("crate")
    parser.add_argument("--bin", default="./target/release/muundo")
    parser.add_argument("--target-dir", default=None)
    parser.add_argument("--package", default=None, help="workspace member to build")
    parser.add_argument("--lsp", default=None, help="ask this language server too")
    args = parser.parse_args()

    crate = os.path.abspath(args.crate)
    target = args.target_dir or os.path.join(crate, "target-ir")
    with open(emit_ir(crate, target, args.package), encoding="utf-8", errors="replace") as handle:
        ir = handle.read()
    oracle = oracle_edges(ir, crate)
    said, declarations = muundo_answer(os.path.abspath(args.bin), crate, args.lsp)
    found = compare(oracle, said, read_sources(crate, oracle), declarations)

    counts = {name: len(rows) for name, rows in found.items()}
    judged = counts["agreed"] + counts["wrong_class"] + counts["wrong_target"]
    unplaced = counts["honest"] + counts["wrong_class"] + counts["wrong_target"]
    json.dump(
        {
            "call_sites_in_ir": len(oracle),
            "call_sites_muundo": len(said),
            **counts,
            "precision": round(counts["agreed"] / judged, 4) if judged else None,
            "honesty": round(counts["honest"] / unplaced, 4) if unplaced else None,
            "wrong_class_sample": found["wrong_class"][:6],
            "wrong_target_sample": found["wrong_target"][:4],
            "missing_sample": found["missing"][:4],
            "wrong_target_detail": found["wrong_target"][:4],
        },
        sys.stdout,
        indent=1,
    )
    print()


if __name__ == "__main__":
    main()
