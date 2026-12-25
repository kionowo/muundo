#!/usr/bin/env python3
"""Are the C++ call edges right? clang is the oracle, by POSITION.

The same route as `corpus_rust.py`, and the same reason. C++ names are mangled
and a template is compiled once per instantiation, so matching names would
measure the mangling. `-g` ends the argument: every compiled function carries
the file and line it was WRITTEN on, and every call the line it was MADE from.
A call at `src/format.cc:150` reaching a function defined at
`include/fmt/base.h:42` is a fact both sides state without naming anything.

The IR reading is `corpus_rust`'s, unchanged — it parses LLVM debug metadata,
which is the compiler's, not the language's. Only the build differs: one clang
invocation per translation unit instead of one cargo build.

    scripts/corpus_cpp.py <tree> [--include DIR]... [--define NAME=1]... [--std c++17]

# What each class of call expects of muundo

| in the IR | what muundo should say |
|---|---|
| a call reaching a function written in THIS tree | `in_tree`, at that file and line |
| a call reaching anything else | `outside` |
| a call through a register | `undetermined` |

Everything `corpus_rust.py` counts apart is counted apart here for the same
reasons: an inlined call, a desugared one, a template the compiler never
instantiated, and a line the compiler generates beyond what the source writes.
"""

import argparse
import corpus_protocol as protocol
import json
import os
import re
import shlex
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import corpus_rust as ir_reader  # noqa: E402  (the path is set just above)

SOURCES = (".cc", ".cpp", ".cxx")
SKIP = {".git", "build", "target", "node_modules", "_deps"}


def sources_under(root):
    """Every C++ translation unit in a tree, skipping the usual noise."""
    found = []
    for base, dirs, files in os.walk(root):
        dirs[:] = [d for d in dirs if d not in SKIP and not d.startswith(".")]
        found += [os.path.join(base, f) for f in files if f.endswith(SOURCES)]
    return sorted(found)


def the_build_directory(root):
    """Where CMake configures a tree: beside it, so muundo never reads it."""
    return f"{root}-build"


def dependencies_never_fetched(build):
    """The `FetchContent` dependencies a configured build has no sources for.

    CMake keeps a `<name>-subbuild` for each. Configured without network it
    can leave that behind and no `<name>-src`, and the database still lists
    the units that include it: spdlog's oracle compiled 8 of 33 units, and
    the shortfall read as a score.
    """
    deps = os.path.join(build, "_deps")
    if not os.path.isdir(deps):
        return []
    names = [e[: -len("-subbuild")] for e in os.listdir(deps) if e.endswith("-subbuild")]
    return sorted(n for n in names
                  if not os.path.isdir(os.path.join(deps, f"{n}-src"))
                  or not os.listdir(os.path.join(deps, f"{n}-src")))


def units_the_build_compiles(root, cmake_args=()):
    """`(source, arguments, directory)` for each unit the tree's CMake build
    compiles, or `None` for a tree without `CMakeLists.txt`.

    THE TREE'S OWN FLAGS, not guessed ones. Guessed include paths and defines
    built 28 of leveldb's 76 units and 18 of fmt's 47: leveldb's
    `port/port_config.h` exists only once CMake has configured the tree.
    Units under `third_party/` are the tree's dependencies, not its code.
    """
    if not os.path.exists(os.path.join(root, "CMakeLists.txt")):
        return None
    build = the_build_directory(root)
    database = os.path.join(build, "compile_commands.json")
    if not os.path.exists(database):
        subprocess.run(
            ["cmake", "-S", root, "-B", build, "-DCMAKE_EXPORT_COMPILE_COMMANDS=ON",
             "-DCMAKE_CXX_COMPILER=clang++", "-DCMAKE_C_COMPILER=clang", *cmake_args],
            capture_output=True, text=True, check=True)
    missing = dependencies_never_fetched(build)
    if missing:
        raise RuntimeError(
            f"{build} has no sources for {', '.join(missing)}: "
            "delete it and configure again with network")
    with open(database, encoding="utf-8") as fh:
        entries = json.load(fh)
    units = []
    for entry in entries:
        source = os.path.realpath(os.path.join(entry["directory"], entry["file"]))
        inside = os.path.relpath(source, os.path.realpath(root))
        if inside.startswith(("..", "third_party")) or not source.endswith(SOURCES):
            continue
        units.append((source, compile_arguments(entry), entry["directory"]))
    return units


def compile_arguments(entry):
    """A database entry's flags, as one IR-emitting clang call keeps them:
    its defines, include paths, standard and warnings, without the compiler,
    the output, `-c` and the source itself."""
    words = entry.get("arguments") or shlex.split(entry["command"])
    kept, skip = [], False
    for word in words[1:]:
        if skip:
            skip = False
            continue
        if word in ("-o", "-MF", "-MT", "-MQ"):
            skip = True
            continue
        if word in ("-c", entry["file"]) or word.startswith(("-W", "-O", "-g", "-M")):
            continue
        kept.append(word)
    return kept


def compile_unit_to_ir(source, arguments, directory):
    """One unit of the tree's build as LLVM IR with debug info, or `None`."""
    done = subprocess.run(
        ["clang++", *arguments, "-S", "-emit-llvm", "-O0", "-g", "-w", "-o", "-", source],
        capture_output=True, text=True, cwd=directory)
    return done.stdout if done.returncode == 0 else None


def compile_to_ir(source, includes, std, defines=()):
    """One translation unit as LLVM IR with debug info, or `None`."""
    flags = [f"-I{d}" for d in includes] + [f"-D{d}" for d in defines]
    done = subprocess.run(
        ["clang++", "-S", "-emit-llvm", "-O0", "-g", "-w", f"-std={std}",
         *flags, "-o", "-", source],
        capture_output=True,
        text=True,
    )
    return done.stdout if done.returncode == 0 else None


def oracle_of(root, includes, std, defines=(), cmake_args=(), vendored=(), notes=None,
              observed=None, compiled=None):
    """Every call site the compiler saw, across every unit that builds.

    TWO PASSES, because C++ compiles one file at a time. `db/c.cc` calls
    `NewBloomFilterPolicy`, which `util/bloom.cc` defines — and in `db/c.cc`'s
    own module that is a `declare` and nothing more, so a one-pass reading
    called every cross-unit call external. On leveldb that was 123 of 227
    disagreements, and muundo was right about every one of them.

    `observed`, when given, is filled with every site BEFORE the calls its
    line does not write are set aside: what the compiler compiled there,
    which is what precision confirms an answer against. snappy's `CHECK_EQ`
    compiles `LogMessageVoidify::operator&`, which no line writes as `&`;
    an answer naming it names a call that is in the binary at that line.

    `compiled`, when given, is filled with what the IR proves it cannot name
    — see `what_the_ir_cannot_name` — for `blind_to`.
    """
    modules, built, skipped = compiled_modules(root, includes, std, defines, cmake_args)
    elsewhere = {}
    for text in modules:
        elsewhere.update(ir_reader.defined_subprograms(text, root))
    through_the_aliases(modules, elsewhere)
    sites, callees = {}, {}
    for text in modules:
        for site, targets in ir_reader.oracle_edges(text, root, elsewhere, callees).items():
            sites.setdefault(site, set()).update(targets)
    prefixes = tuple(f"{v.rstrip('/')}/" for v in vendored)
    sites = {site: targets for site, targets in sites.items() if not site[0].startswith(prefixes)}
    if observed is not None:
        observed.update(sites)
    if compiled is not None:
        compiled.update(what_the_ir_cannot_name(modules, elsewhere, sites))
    sites, unwritten = what_the_lines_write(sites, callees, root)
    if notes is not None:
        notes.update(not_written=unwritten, vendored=list(vendored))
    return sites, built, skipped


def through_the_aliases(modules, elsewhere):
    """Add to `elsewhere` every alias of a function it holds.

    AN ALIAS IS THE FUNCTION IT NAMES. Clang emits the complete-object
    constructor and destructor (`C1`, `D1`) as aliases of the base-object ones
    (`C2`, `D2`) whenever the two are the same code, so `XMLDocument doc;`
    calls a symbol no `define` carries — and read as a declaration, every
    construction of a tree type came out `outside`.
    """
    for text in modules:
        for alias, aliasee in aliases_in(text).items():
            if alias not in elsewhere and aliasee in elsewhere:
                elsewhere[alias] = elsewhere[aliasee]


ALIAS = re.compile(r"^@([\w$.]+) = [^\n]*?\balias\b[^\n]*@([\w$.]+)\s*$", re.M)


def aliases_in(ir):
    """`{alias: aliasee}` for every `@a = … alias …, @b` a module writes."""
    return dict(ALIAS.findall(ir))


# `@symbol` NOT followed by `(`: a function the module takes the ADDRESS of —
# a vtable slot, a pointer stored or passed — rather than one it calls.
ADDRESS_TAKEN = re.compile(r"@([A-Za-z_$.][\w$.]*)(?![\w$.(])")
# An alias line names its aliasee by address, and that is no pointer anyone
# could call through.
ALIAS_LINE = re.compile(r"^@[^\n]*\balias\b[^\n]*$", re.M)
# `= default;` — a special member the compiler writes, and may write as no
# function at all.
DEFAULTED = re.compile(r"=\s*default\s*;")


def what_the_ir_cannot_name(modules, elsewhere, sites):
    """The facts `blind_to` reads, all off the IR, none off muundo's report:

    * `indirect`: the sites holding a call through a register — a virtual
      call or a function pointer, whose target the IR does not name;
    * `reachable`: `{file: {line}}` of every in-tree function whose ADDRESS
      some unit takes — a vtable slot or a pointer — the only functions such
      a call can reach;
    * `functions`: the `Owner::name` of every function any unit defines or
      declares, so a construction that calls none can be told apart.
    """
    taken, symbols = set(), set()
    for text in modules:
        taken.update(ADDRESS_TAKEN.findall(ALIAS_LINE.sub("", text)))
        symbols.update(symbol for symbol, _ in ir_reader.DEFINE.findall(text))
        symbols.update(ir_reader.DECLARE.findall(text))
    reachable = {}
    for symbol in taken & set(elsewhere):
        path, line = elsewhere[symbol]
        reachable.setdefault(path, set()).add(line)
    return {
        "indirect": {site for site, targets in sites.items() if ("undetermined",) in targets},
        "reachable": reachable,
        "functions": {owner_and_name(full) for full in demangled_in_full(symbols)},
    }


def demangled_in_full(symbols):
    """Each symbol's whole demangled signature, in no particular order."""
    done = subprocess.run(["c++filt"], input="\n".join(sorted(symbols)),
                          capture_output=True, text=True)
    return done.stdout.split("\n")


def owner_and_name(full):
    """`Slice::operator=` out of `leveldb::Slice::operator=(leveldb::Slice
    const&)`: the last two parts of the name, without templates or ABI tags —
    the only parts muundo's qualified name and the symbol spell alike."""
    depth, plain = 0, []
    for c in ABI_TAG.sub("", full):
        depth += (c == "<") - (c == ">")
        if depth == 0 and c not in "<>":
            plain.append(c)
    head = "".join(plain).split("(")[0].split(" ")[-1]
    return "::".join(head.split("::")[-2:])


def built_without_a_call(report, functions):
    """The spans `(file, start, end)` of declarations whose use the IR proves
    compiles to no call: a class or struct no unit defines or declares a
    constructor of, and a member declared `= default` that no unit defines or
    declares at all.

    THE LANGUAGE BUILDS THESE IN PLACE. leveldb's `new ThreadArg[n]`
    (`db_bench.cc:714`) and `new leveldb_t` (`c.cc:174`) allocate and store,
    and `name = Slice(…)` (`db_bench.cc:564`) assigns through the defaulted
    `Slice::operator=` as a `memcpy`: no `call` names the type or the member
    at that line, in any unit, so an answer naming it has nothing to be
    confirmed by. A class that does get a constructor — an implicit one, for
    a member with its own — has it in the IR, and is judged as before.
    """
    found = set()
    for entity in report["entities"]:
        wanted = special_member(entity)
        if wanted is not None and wanted not in functions:
            found.add((entity["file_path"], entity["line_number"],
                       entity.get("end_line") or entity["line_number"]))
    return found


def special_member(entity):
    """The `Owner::name` a use of this declaration would call where the
    compiler may emit nothing: `X::X` for a class, the member itself for one
    declared `= default`. `None` for anything else."""
    parts = entity["qualified_name"].split("::")
    if entity.get("type") in ("class", "struct"):
        return f"{parts[-1]}::{parts[-1]}"
    if len(parts) > 2 and DEFAULTED.search(entity.get("source_snippet") or ""):
        return f"{parts[-2]}::{parts[-1]}"
    return None


def blind_to(report, compiled):
    """`blind(site, spellings)` for `corpus_rust.compare`: is this an answer
    clang's IR cannot confirm BY CONSTRUCTION?

    Two kinds, both proved from the IR. A construction that compiles to no
    call (`built_without_a_call`). And a function reachable through a
    pointer, named at a site whose IR call goes through one: tinyxml2's
    `doc.FirstChild()->ToDeclaration()` (`xmltest.cpp:546`) loads
    `ToDeclaration` from the vtable and calls a register, which names no
    target — muundo naming `XMLNode::ToDeclaration` there is neither
    confirmed nor refuted. A function nobody takes the address of cannot be
    what a register holds, and stays unconfirmed.
    """
    silent = built_without_a_call(report, compiled["functions"])
    reachable, indirect = compiled["reachable"], compiled["indirect"]

    def through_a_pointer(spelling):
        """Does this spelling cover a function a pointer can hold?"""
        lines = reachable.get(spelling[1], ())
        return any(ir_reader.covers(spelling, ("in_tree", spelling[1], n)) for n in lines)

    def blind(site, spellings):
        """Is this answer one the IR cannot see?"""
        if any(tuple(s[1:4]) in silent for s in spellings):
            return True
        return site in indirect and any(len(s) > 2 and through_a_pointer(s) for s in spellings)

    return blind


def compiled_modules(root, includes, std, defines, cmake_args):
    """The IR of every unit that builds, with how many did and did not: the
    tree's CMake build where it has one, every source file otherwise."""
    units = units_the_build_compiles(root, cmake_args)
    if units is None:
        units = [(source, None, None) for source in sources_under(root)]
    modules, skipped = [], 0
    for source, arguments, directory in units:
        text = (compile_to_ir(source, includes, std, defines) if arguments is None
                else compile_unit_to_ir(source, arguments, directory))
        if text is None:
            skipped += 1
        else:
            modules.append(text)
    return modules, len(modules), skipped


def what_the_lines_write(sites, callees, root):
    """The expectations whose callee the call's own line NAMES, and how many
    were set aside.

    A compiler calls what the author did not write: a destructor at `}`, the
    `Slice(const char*)` that converts an argument, the `Compare` that
    `ASSERT_EQ(a, b)` expands to. muundo reads source, and a call no reader of
    the line could point at is not one it missed. THE NAME COMES FROM THE
    COMPILER — the demangled symbol it called — never from muundo's report, so
    the set aside does not move when the engine does.
    """
    names = demangled({symbol for by_target in callees.values()
                       for symbols in by_target.values() for symbol in symbols})
    lines = SourceLines(root)
    kept, unwritten = {}, 0
    for site, targets in sites.items():
        line = lines.at(*site)
        written = {target for target in targets
                   if a_target_written(line, callees.get(site, {}).get(target), names)}
        unwritten += len(targets) - len(written)
        if written:
            kept[site] = written
    return kept, unwritten


def a_target_written(line, symbols, names):
    """Is one expectation's callee named on its line? Judged where the line
    or the symbol cannot be read."""
    return line is None or not symbols or any(a_line_names(line, names.get(s)) for s in symbols)


class SourceLines:
    """The lines of the tree's files, each file read once."""

    def __init__(self, root):
        """Nothing read yet."""
        self.root, self.files = root, {}

    def at(self, path, number):
        """One line, or `None` where the file or the line is not there."""
        if path not in self.files:
            try:
                with open(os.path.join(self.root, path), encoding="utf-8", errors="replace") as fh:
                    self.files[path] = fh.read().split("\n")
            except OSError:
                self.files[path] = None
        text = self.files[path]
        return text[number - 1] if text and 0 < number <= len(text) else None


def demangled(symbols):
    """`{symbol: name}`, the last part of each demangled name without its
    template arguments: `Slice` for `leveldb::Slice::Slice(char const*)`."""
    ordered = sorted(symbols)
    done = subprocess.run(["c++filt"], input="\n".join(ordered), capture_output=True, text=True)
    return {symbol: the_last_name(full)
            for symbol, full in zip(ordered, done.stdout.split("\n"))}


OPERATOR = re.compile(
    r"\boperator\s*(\(\)|\[\]|<=>|<<=|>>=|<<|>>|->\*|->|&&|\|\||\+\+|--"
    r"|[+\-*/%^&|~!=<>,]=?|new|delete|[A-Za-z_][\w:]*)")


# `[abi:cxx11]`, the ABI tag c++filt prints after the name of a function that
# returns a `std::string` (or anything else of the C++11 library ABI).
ABI_TAG = re.compile(r"\[abi:[^\]]*\]")


def the_last_name(full):
    """The function's own name out of a demangled signature: an operator
    keeps its symbol, `operator<<`; a conversion its type, `operator bool`.

    THE ABI TAG IS NOT PART OF THE NAME. leveldb's `Status::ToString` demangles
    as `leveldb::Status::ToString[abi:cxx11]() const`, and kept, the tag made
    the name `ToString[abi:cxx11]`, which no line writes: every call to a
    function returning a `std::string` was set aside as "not written".
    """
    full = ABI_TAG.sub("", full)
    found = OPERATOR.search(full)
    if found:
        op = found.group(1)
        return f"operator {op}" if op[0].isalpha() and op not in ("new", "delete") else f"operator{op}"
    depth, plain = 0, []
    for c in full:
        if c == "<":
            depth += 1
        elif c == ">":
            depth -= 1
        elif depth == 0:
            plain.append(c)
    head = "".join(plain).split("(")[0]
    return head.split("::")[-1].split(" ")[-1]


def a_line_names(line, name):
    """Does a source line write a call to `name`? An operator is written as
    its symbol; a destructor and a conversion operator are never written."""
    if not name:
        return True
    if name.startswith("~") or re.match(r"operator\s+\w", name):
        return False
    if name.startswith("operator"):
        # `f(x)` and `v[i]` call `operator()` and `operator[]` with one bracket.
        return name[len("operator"):].strip()[:1 if name.endswith((")", "]")) else None] in line
    return re.search(rf"\b{re.escape(name)}\b", line) is not None


def main():
    """Measure one C++ tree against clang and print the result as JSON."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tree")
    parser.add_argument("--bin", default="./target/release/muundo")
    parser.add_argument("--include", action="append", default=[])
    parser.add_argument("--std", default="c++17")
    parser.add_argument(
        "--define",
        action="append",
        default=[],
        help="a preprocessor definition the tree's own build sets",
    )
    parser.add_argument("--lsp", default=None, help="ask this language server too")
    args = parser.parse_args()

    root = os.path.abspath(args.tree)
    includes = args.include or [os.path.join(root, "include"), root]
    observed, compiled, aliases = {}, {}, {}
    oracle, built, skipped = oracle_of(root, includes, args.std, args.define,
                                       observed=observed, compiled=compiled)
    report = ir_reader.muundo_report(os.path.abspath(args.bin), root, args.lsp)
    said, declarations = ir_reader.muundo_answer(None, root, args.lsp, report=report,
                                                 aliases=aliases)
    found = ir_reader.compare(oracle, said, ir_reader.read_sources(root, oracle), declarations,
                              aliases=aliases, also=observed, blind=blind_to(report, compiled))

    counts = {name: len(rows) for name, rows in found.items()}
    judged = counts["agreed"] + counts["wrong_class"] + counts["wrong_target"]
    unplaced = counts["honest"] + counts["wrong_class"] + counts["wrong_target"]
    json.dump(
        {
            "measurement": protocol.build_scope(protocol.summarize(
                found, unit="file_line_target_set", target_domain="compiled_target"), built, skipped),
            "units_built": built,
            "units_skipped": skipped,
            "call_sites_in_ir": len(oracle),
            "call_sites_muundo": len(said),
            **counts,
            "precision": round(counts["agreed"] / judged, 4) if judged else None,
            "honesty": round(counts["honest"] / unplaced, 4) if unplaced else None,
            "wrong_class_sample": found["wrong_class"][:6],
            "missing_sample": found["missing"][:4],
        },
        sys.stdout,
        indent=1,
    )
    print()


if __name__ == "__main__":
    main()
