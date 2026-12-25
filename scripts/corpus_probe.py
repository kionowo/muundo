#!/usr/bin/env python3
"""Does muundo see what is there? Twist the code and check the answer moved.

Every other harness here compares muundo against another tool — clang, rustc,
a reviewed corpus — and most of the work goes into making two vocabularies of
names meet. That is where the Rust harness is stuck, and Ada has no second tool
at all.

This one asks nothing of anybody. It CHANGES the source in a way chosen in
advance, so the right answer is known without an oracle, and it reads only
muundo's own two reports. The trick is a name that exists exactly once in the
universe: a call site is rewritten to call `muundo_probe_7`, and that name is
then declared in a place we picked — or in no place at all.

| probe | the twist | the law |
|---|---|---|
| `same_file` | declared at the top level of the CALLER'S OWN file | must be `in_tree` |
| `other_file` | declared in ANOTHER file, with the import the language needs | must be `in_tree` |
| `nowhere` | declared nowhere | must NEVER be `in_tree` |

`other_file` is the one that reaches cross-file resolution — an `#include`
graph, a `use`, a `from x import y`, a package. That is where a tool loses
edges quietly, and where the C++ rules this project does not yet measure live.

Both verdicts are absolute, not comparative. A `same_file` probe that stays
`undetermined` means muundo cannot see a declaration sitting in the same file
as the call — a miss, with no interpretation needed. A `nowhere` probe that
comes back `in_tree` means it bound a name to a declaration that does not
exist. Neither needs a second tool, and both read the same in every language.

Usage:
    scripts/corpus_probe.py <tree> --lang c --bin ./target/release/muundo
"""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys

PREFIX = "muundo_probe_"

# A name that is a KEYWORD somewhere is not a call site, whatever a report
# says. `func() int { … }()` is Go's anonymous function invoked on the spot,
# and muundo used to publish its callee as `func`: the harness then renamed the
# keyword, the file stopped parsing from that line on, and 91 probes in one Go
# file came back as muundo losing edges it had never lost.
KEYWORDS = frozenset(
    {"func", "function", "fn", "lambda", "new", "return", "if", "for", "while",
     "switch", "catch", "match", "do", "defer", "go", "yield", "await", "in",
     "is", "not", "and", "or", "with", "use", "type", "struct", "class"}
)

# Per language: which files carry code, and how a TOP-LEVEL function is written.
# Only languages that HAVE a top-level function are here; Java, C# and Kotlin
# need a class to put one in, which is a different twist.
LANGUAGES = {
    "c": ([".c"], "\nint {name}({params}) {{ return 0; }}\n"),
    "cpp": ([".cpp", ".cc", ".cxx"], "\nint {name}({params}) {{ return 0; }}\n"),
    "rust": ([".rs"], "\npub fn {name}({params}) -> i32 {{ 0 }}\n"),
    "python": ([".py"], "\n\ndef {name}({params}):\n    return 0\n"),
    "typescript": ([".ts"], "\nexport function {name}({params}) {{ return 0; }}\n"),
    # TSX is TypeScript with JSX, and ArkTS is TypeScript plus nine node kinds:
    # a top-level function is written the same way in all three.
    "tsx": ([".tsx"], "\nexport function {name}({params}) {{ return 0; }}\n"),
    "arkts": ([".ets"], "\nexport function {name}({params}) {{ return 0; }}\n"),
    "javascript": ([".js"], "\nexport function {name}({params}) {{ return 0; }}\n"),
    "go": ([".go"], "\nfunc {name}({params}) int {{ return 0 }}\n"),
    "kotlin": ([".kt"], "\nfun {name}({params}): Int = 0\n"),
    # `None` where the language has NO top-level function: a probe that plants
    # one would be writing something the language does not have. Java, C# and
    # Kotlin-in-a-class are reached by the member probe instead.
    "java": ([".java"], None),
    "csharp": ([".cs"], None),
    "ada": ([".adb"], "\n   function {name} return Integer is\n   begin\n      return 0;\n   end {name};\n"),
}

# Where a planted declaration goes, when the end of the file is the wrong place.
# An Ada package body ends with `end <Name>;` and everything must sit before it.
ADA_TAIL = re.compile(r"^\s*end\s+[\w.]+\s*;", re.I)
# The outermost `begin`: column zero, nothing else on the line.
ADA_BEGIN = re.compile(r"^begin\s*$", re.I)

# Where a declaration goes when it must live in ANOTHER file, and what the
# caller then has to say to reach it. One sibling module per probed file, made
# by this harness, so the reach being tested is the language's own and not an
# accident of the project's layout.
MODULE = "muundo_probe_mod"
ELSEWHERE = {
    # language: (module suffix, header suffix, declaration for the header,
    #            import line, one import per NAME rather than per file)
    "c": (".c", ".h", "int {name}({params});\n", '#include "%s.h"\n' % MODULE, False),
    "cpp": (".cpp", ".h", "int {name}({params});\n", '#include "%s.h"\n' % MODULE, False),
    "python": (".py", None, None, "from {where} import {name}\n", True),
    "typescript": (".ts", None, None, "import {{{name}}} from './%s';\n" % MODULE, True),
    "tsx": (".tsx", None, None, "import {{{name}}} from './%s';\n" % MODULE, True),
    "arkts": (".ets", None, None, "import {{{name}}} from './%s';\n" % MODULE, True),
    "javascript": (".js", None, None, "import {{{name}}} from './%s.js';\n" % MODULE, True),
    "rust": (".rs", None, None, "use crate::%s::{name};\n" % MODULE, True),
    "ada": (".adb", ".ads", "   function {name} return Integer;\n",
            "with %s; use %s;\n" % (MODULE.title(), MODULE.title()), False),
    # Go and Kotlin make a top-level name visible across files of the SAME
    # package with no import at all, so the sibling carries the caller's own
    # package clause and nothing is added to the caller.
    "go": (".go", None, None, "", False),
    "kotlin": (".kt", None, None, "", False),
    # Java and C# have no top-level function, so the sibling is a class of
    # static members and the caller imports them STATICALLY — which is what
    # makes the bare rewritten call reach them.
    # NAMED, not `.*`: a wildcard static import binds nothing muundo can follow,
    # and all 11 of gson's `other_file` probes failed on that alone.
    "java": (".java", None, None,
             "import static {package}%s.{name};\n" % MODULE.title(), True),
    "csharp": (".cs", None, None, "using static {package}%s;\n" % MODULE.title(), False),
}

# The package or namespace a file declares, which the sibling must repeat.
PACKAGE = {
    "go": re.compile(r"^\s*package\s+([\w.]+)", re.M),
    "kotlin": re.compile(r"^\s*package\s+([\w.]+)", re.M),
    "java": re.compile(r"^\s*package\s+([\w.]+)\s*;", re.M),
    "csharp": re.compile(r"^\s*namespace\s+([\w.]+)", re.M),
}
# How the sibling wraps its parts, for languages that need a container.
WRAPPED = {
    "java": "package {package};\n\npublic class %s {{\n{parts}}}\n" % MODULE.title(),
    "csharp": "namespace {package};\n\npublic static class %s {{\n{parts}}}\n" % MODULE.title(),
    "go": "package {package}\n\n{parts}",
    # A Kotlin file may declare NO package — a Gradle build script does not —
    # and writing `package ` with nothing after it is not Kotlin.
    "kotlin": "{package}\n{parts}",
}
# `new X()` REACHES A TYPE, so a construction probe plants one. Only in the
# caller's own file: a sibling module reachable bare differs per language —
# Java and C# want a top-level class in the same package, the TypeScript
# family an export and an import, C++ an include — and the two laws that
# matter, "it is there" and "it is nowhere", need neither.
#
# The declaration goes at the END of the file, except in C++, where a type has
# to be complete before it is used and the top of the file is the only place
# that is always before. A class written after its use is still in the
# module's scope in the TypeScript family; what is measured is resolution.
TYPES = {
    "java": "\nclass {name} {{ }}\n",
    "csharp": "\npublic class {name} {{ }}\n",
    "cpp": "\nstruct {name} {{}};\n",
    "typescript": "\nexport class {name} {{}}\n",
    "tsx": "\nexport class {name} {{}}\n",
    "arkts": "\nexport class {name} {{}}\n",
    "javascript": "\nexport class {name} {{}}\n",
}

# Java and C# have no top-level function, so `same_file` means something else
# there: a STATIC member of the class the call already sits in, reached by a
# bare name with no receiver. It is the same law — the declaration is in the
# caller's own file and the edge must be `in_tree` — written the way the
# language writes it. An `interface` is left out: Java allows a static method
# in one and refuses to call it unqualified.
IN_CLASS = {
    "java": "\n    public static int {name}({params}) {{ return 0; }}\n",
    "csharp": "\n    public static int {name}({params}) {{ return 0; }}\n",
}
HOLDS_A_STATIC = ("class", "struct", "record", "enum")

# The member shape a wrapped sibling holds, when a top-level function is not one.
PENDING = {}
WRAPPED_MEMBER = {
    "java": "    public static int {name}({params}) {{ return 0; }}\n",
    "csharp": "    public static int {name}({params}) {{ return 0; }}\n",
}

# Which probe each call site gets, in turn, so no probe can be explained by
# which file or which part of a file it landed in.
ROTATION = ("same_file", "other_file", "nowhere")


# A member, written so it can sit beside the one the call already resolved to.
# Only languages whose methods live INSIDE the type's body: Go writes them at
# the top level with a receiver, which is a different twist.
MEMBERS = {
    "python": "def {name}(self{more}):\n    return 0\n",
    "cpp": "int {name}({params}) {{ return 0; }}\n",
    "rust": "pub fn {name}(&self{more}) -> i32 {{ 0 }}\n",
    "typescript": "{name}({params}) {{ return 0; }}\n",
    "tsx": "{name}({params}) {{ return 0; }}\n",
    "arkts": "{name}({params}) {{ return 0; }}\n",
    "javascript": "{name}({params}) {{ return 0; }}\n",
    "java": "public int {name}({params}) {{ return 0; }}\n",
    "csharp": "public int {name}({params}) {{ return 0; }}\n",
    "kotlin": "fun {name}({params}): Int = 0\n",
    # Go writes a method at the TOP LEVEL with a receiver, so the sibling has
    # to carry the same receiver as the method it sits beside. `{recv}` is
    # filled from that method's own signature; every other language ignores it.
    "go": "\nfunc {recv} {name}({params}) int {{ return 0 }}\n",
}

# What a container that holds SIGNATURES accepts instead of an implementation.
# `type KyRequest = { clone: () => KyRequest }` takes `m(): number;` and not
# `m() { return 0; }`, which is not TypeScript at all — the file stopped
# parsing from there on, and 20 probes failed at once the day the written-type
# rule made those call sites reachable.
SIGNATURES = {
    "typescript": "{name}({params}): number;\n",
    "tsx": "{name}({params}): number;\n",
    "arkts": "{name}({params}): number;\n",
    "java": "int {name}({params});\n",
    "csharp": "int {name}({params});\n",
    "kotlin": "fun {name}({params}): Int\n",
}

# `func (t *Tree) Insert(...)` — the receiver, parentheses included.
GO_RECEIVER = re.compile(r"^\s*func\s+(\([^)]*\))")


# How a probe spells ONE parameter, and what an empty list looks like.
#
# A planted `f()` under a call site that passes two arguments is not a
# declaration the language makes visible — it is a program that does not
# compile. It went unnoticed until muundo began reading argument counts, and
# then 150 probes failed at once across eight languages. The types do not have
# to match: nothing compiles these trees, and the count is what is read.
PARAMETERS = {
    "c": ("int a{}", "void"),
    "cpp": ("int a{}", ""),
    "rust": ("a{}: i32", ""),
    "python": ("a{}", ""),
    "typescript": ("a{}: any", ""),
    "tsx": ("a{}: any", ""),
    "arkts": ("a{}: any", ""),
    "javascript": ("a{}", ""),
    "go": ("a{} int", ""),
    "kotlin": ("a{}: Any?", ""),
    "java": ("Object a{}", ""),
    "csharp": ("object a{}", ""),
    "ada": ("A{} : Integer", ""),
}

# How far a call's argument list may run before this gives up on counting it.
ARGUMENT_WINDOW = 40


def parameters(language, count, lead=False):
    """The parameter list a planted declaration needs to accept `count` args.

    `lead` writes it with a leading comma, for the shapes that already carry a
    receiver — Python's `self`, Rust's `&self`.
    """
    one, empty = PARAMETERS[language]
    if count == 0:
        return "" if lead else empty
    written = ", ".join(one.format(index) for index in range(count))
    return f", {written}" if lead else written


def filling(language, fresh, count):
    """Everything a planted declaration's template needs."""
    return {
        "name": fresh,
        "params": parameters(language, count),
        "more": parameters(language, count, lead=True),
    }


def arguments_passed(lines, index, name):
    """How many arguments the call to `name` at `lines[index]` passes.

    `None` when the argument list does not close within reach. A site whose
    count cannot be read is left alone rather than measured: the probe would
    plant a declaration the call could not reach, and would then be measuring
    its own planting.
    """
    text = "".join(lines[index : index + ARGUMENT_WINDOW])
    at = text.find(name)
    if at < 0:
        return None
    at = text.find("(", at + len(name))
    if at < 0:
        return None
    return closed_count(text[at:])


def closed_count(text):
    """Count the arguments of a bracketed list, or `None` while it stays open.

    The SEGMENTS that hold something are counted, not the commas: a trailing
    comma is legal in Kotlin, Rust and Python, and counting commas made okio's
    fifteen-element `listOf(…,)` look like sixteen arguments.
    """
    depth, filled, holds = 0, 0, False
    for char in text:
        depth += ("([{".find(char) >= 0) - (")]}".find(char) >= 0)
        if depth == 0:
            return filled + (1 if holds else 0)
        if depth == 1 and char == ",":
            filled += 1 if holds else 0
            holds = False
        elif not char.isspace() and (depth > 1 or char not in "([{"):
            holds = True
    return None


def count_in_file(tree, relative, line, name):
    """The same count, read from a file this caller has not opened."""
    try:
        with open(os.path.join(tree, relative), encoding="utf-8", errors="replace") as handle:
            lines = handle.readlines()
    except OSError:
        return None
    return arguments_passed(lines, line - 1, name)


def run(args):
    """A command, its output, and a failure that names the command."""
    done = subprocess.run(args, capture_output=True, text=True)
    if done.returncode != 0:
        raise RuntimeError(f"{args[0]} exited {done.returncode}: {done.stderr[:300]}")
    return done.stdout


def analyse(binary, root):
    """One report for one tree."""
    return json.loads(run([binary, "analyze", "--root", root, "--output", "compact"]))["data"]


def crate_src_of(relative):
    """The `src/` directory of the Rust crate this file belongs to, or `None`.

    A workspace has one per member: `clap_builder/src/builder/command.rs` is
    not in `clap/src/`, and `use crate::x` there names clap_builder's own root.
    Anchoring every probe at the tree's top-level `src/` reached one crate of
    eleven in clap, whose 102 call sites are all in documentation — so clap
    measured nothing at all.

    `None` for a file that is its OWN crate root and not part of a library:
    `build.rs`, and anything under `src/bin/`. `use crate::…` there points at
    that file, so the import this harness writes could not work — and muundo
    answering `unresolved` was right.
    """
    parts = relative.split("/")
    if "src" not in parts:
        return None
    at = parts.index("src")
    if parts[at + 1 : at + 2] == ["bin"]:
        return None
    return "/".join(parts[: at + 1])


def inside_the_module_tree(relative, language):
    """Is this file part of the unit the imports will name?"""
    if language != "rust":
        return True
    return crate_src_of(relative) is not None


def declaration_lines(report):
    """Where each name is DECLARED: `(file, line, name)`.

    A call written on the same line as a declaration of the same name —
    Kotlin's `actual fun base64(): String = commonBase64()` — would otherwise
    have its DECLARATION renamed and the call left alone. The probe then
    vanished and looked like muundo losing an edge.
    """
    return {
        (e["file_path"], e["line_number"], e["name"])
        for e in report["entities"]
    }


def bare_call_sites(report, extensions, language):
    """Call sites this harness can rewrite: a BARE name, in a code file.

    A qualified callee (`a.b()`, `A::b()`) is left alone — replacing it with a
    bare fresh name would change what KIND of call it is, and the probe would
    then measure the rewrite rather than the tool.
    """
    declared = declaration_lines(report)
    seen, sites = set(), []
    for edge in report["call_edges"]:
        # A RESOLVED callee is already a qualified name (`a.c::helper`), so the
        # leaf is what the source wrote. Testing the whole field instead threw
        # away every call muundo had resolved — which is most of the ones worth
        # probing.
        name = edge["callee"].split("::")[-1]
        if not name.isidentifier() or name.startswith(PREFIX) or name in KEYWORDS:
            continue
        if not any(edge["file_path"].endswith(ext) for ext in extensions):
            continue
        if not inside_the_module_tree(edge["file_path"], language):
            continue
        key = (edge["file_path"], edge["line_number"], name)
        if key in seen or key in declared:
            continue
        seen.add(key)
        sites.append({"file": edge["file_path"], "line": edge["line_number"], "name": name})
    return sites


def rewrite_call(lines, line_number, name, fresh, qualified=False):
    """Rename ONE call site in place, and say what kind of site it was.

    Returns `"call"`, `"construction"` or `False`.

    `qualified=False` refuses a call written `obj.m()`, `A::m()` or `p->m()`.
    Rewriting one of those to a bare fresh name and declaring that name at the
    top level would make the probe measure the rewrite — a method call has no
    business resolving to a free function. The member probe passes `True`,
    because there the sibling is planted in the type and the receiver stays.
    """
    index = line_number - 1
    if not 0 <= index < len(lines):
        return False
    # A CONSTRUCTION IS NOT A CALL TO A FUNCTION. `new X()` reaches a TYPE, and
    # muundo refuses to bind it to anything else, so the probe plants a type
    # instead of a function — declaring a function and calling it with `new`
    # would measure the rewrite, the same way rewriting `obj.m()` to a bare
    # name would.
    constructs = bool(re.search(rf"\bnew\s+{re.escape(name)}\b", lines[index]))
    pattern = re.compile(rf"{'' if qualified else '(?<![.:>])'}\b{re.escape(name)}\b(?=\s*\()")
    # EXACTLY ONE occurrence, or the site is left alone. `Ok(ok) => Ok(ok)`
    # carries the name twice on one line, once as a PATTERN and once as the
    # call, and rewriting the first renamed the pattern and left the call
    # untouched — the probe then vanished and looked like muundo losing a call.
    #
    # Counted with the QUALIFIED spellings too, which is a second case of the
    # same trap: `Left(l) => Some(Either::Left(l))` has one bare occurrence,
    # and it is the pattern — the edge came from `Either::Left` on the right.
    # A resolved callee is stored under its leaf name, so the two are the same
    # name here and only the whole line tells them apart.
    anywhere = re.compile(rf"\b{re.escape(name)}\b(?=\s*\()")
    if len(pattern.findall(lines[index])) != 1 or len(anywhere.findall(lines[index])) != 1:
        return False
    lines[index] = pattern.sub(fresh, lines[index], count=1)
    return "construction" if constructs else "call"


def python_import(tree, relative):
    """`from .muundo_probe_mod import x` inside a package, plain form outside."""
    package = os.path.exists(os.path.join(tree, os.path.dirname(relative), "__init__.py"))
    return f".{MODULE}" if package else MODULE


def write_sibling(tree, relative, language, bodies, headers):
    """Put the elsewhere-declarations in a module beside the caller's file.

    One module per probed file, written by this harness. Using a file the
    project already has would test that project's layout; this tests the
    language's own reach — an `#include` graph, a `use`, an import.
    """
    module_ext, header_ext, _, _, _ = ELSEWHERE[language]
    directory = os.path.dirname(os.path.join(tree, relative))
    if language in WRAPPED:
        return collect_wrapped(directory, language, module_ext, bodies)
    if language == "rust":
        # A Rust module only exists once ITS OWN crate root says so.
        crate = crate_src_of(relative)
        if crate is None:
            return False
        directory = os.path.join(tree, crate)
        root = next(
            (r for r in ("lib.rs", "main.rs") if os.path.exists(os.path.join(directory, r))),
            None,
        )
        if root is None:
            return False
        # Once per crate. A second `pub mod muundo_probe_mod;` in one root is
        # not Rust, and every crate here has more than one probed file.
        declared = os.path.join(directory, root)
        with open(declared, encoding="utf-8", errors="replace") as handle:
            already = f"pub mod {MODULE};" in handle.read()
        if not already:
            with open(declared, "a", encoding="utf-8") as handle:
                handle.write(f"\npub mod {MODULE};\n")
    if language == "ada":
        return write_ada_sibling(directory, bodies, headers)
    append_to(os.path.join(directory, MODULE + module_ext), bodies)
    if header_ext:
        append_to(os.path.join(directory, MODULE + header_ext), headers)
    return True


def collect_wrapped(directory, language, module_ext, bodies):
    """Remember one file's contribution to a package-scoped sibling.

    ACCUMULATED, never read back and rewritten. Re-splicing the file for every
    probed source cost Go 23 of its 25 `other_file` probes: the trailing-brace
    strip ate the last function's closing brace, and the parts that survived
    were whichever file wrote last.
    """
    package = bodies[0][0] if bodies else None
    if package is None or (language in ("java", "csharp") and not package):
        return False
    path = wrapped_sibling_path(directory, language, module_ext, package)
    if language == "kotlin":
        package = f"package {package}\n" if package else ""
    entry = PENDING.setdefault(path, {"language": language, "package": package, "parts": []})
    entry["parts"].extend(body for _, body in bodies)
    return True


def wrapped_sibling_path(directory, language, module_ext, package):
    """Where a package-scoped sibling goes — the PACKAGE decides, not the
    directory.

    A Go directory holds two packages, `cmpopts` and its external test package
    `cmpopts_test`, and one sibling for both put half the planted names in the
    wrong one. Go also requires a file of an `_test` package to be named
    `*_test.go`.
    """
    stem = MODULE.title() if language == "java" else MODULE
    if language == "go" and package.endswith("_test"):
        stem += "_test"
    return os.path.join(directory, stem + module_ext)


def flush_wrapped():
    """Write every package-scoped sibling, once, with all of its parts."""
    for path, entry in PENDING.items():
        with open(path, "w", encoding="utf-8") as handle:
            handle.write(
                WRAPPED[entry["language"]].format(
                    package=entry["package"], parts="".join(entry["parts"])
                )
            )
    PENDING.clear()


def package_of(lines, language):
    """The package or namespace this file declares, or `None` when it has one
    it does not state — which is a file this probe leaves alone."""
    pattern = PACKAGE.get(language)
    if pattern is None:
        return None
    found = pattern.search("".join(lines[:40]))
    return found.group(1) if found else ""


def write_ada_sibling(directory, bodies, headers):
    """An Ada sibling is a PACKAGE: a spec and a body, each wrapping its parts.

    GROWN, never rewritten. Several probed files share a directory, and
    truncating the package each time left only the last file's declarations —
    12 of 14 `other_file` probes failed on that alone.
    """
    name = MODULE.title()
    grow(os.path.join(directory, MODULE + ".ads"), f"package {name} is\n", headers, name)
    grow(os.path.join(directory, MODULE + ".adb"), f"package body {name} is\n", bodies, name)
    return True


def grow(path, opening, parts, name):
    """Add parts to an Ada package file, creating it the first time."""
    closing = f"end {name};\n"
    body = ""
    if os.path.exists(path):
        with open(path, encoding="utf-8") as handle:
            body = handle.read()[len(opening) : -len(closing)]
    with open(path, "w", encoding="utf-8") as handle:
        handle.write(opening + body + "".join(parts) + closing)


def append_to(path, chunks):
    """Add text to a file, creating it when it is not there yet."""
    if not chunks:
        return
    with open(path, "a", encoding="utf-8") as handle:
        handle.writelines(chunks)


def spliced(lines, tail, language):
    """Put the planted declarations where the language allows them.

    Everything else takes them at the end of the file. An Ada package body ends
    with `end <Name>;`, and a subprogram after that line is outside the package.
    """
    if language != "ada" or not tail:
        return lines + tail
    # A SUBPROGRAM body — `procedure Main is … begin … end Main;` — takes its
    # declarations between `is` and `begin`, and a function written after that
    # `begin` is a statement, which does not parse. The outermost `begin` is
    # the one at column zero; a package body usually has none, and then the
    # end of the package is the right place.
    for index, line in enumerate(lines):
        if ADA_BEGIN.match(line):
            return lines[:index] + tail + lines[index:]
    for index in range(len(lines) - 1, -1, -1):
        if ADA_TAIL.match(lines[index]):
            return lines[:index] + tail + lines[index:]
    return lines + tail


def probe_of(number, language, shape="call"):
    """The probe this call site gets, skipping the ones it cannot take.

    `same_file` needs a TOP-LEVEL function, which Java and C# do not have. They
    take it as a static member of the caller's own class instead — see
    [`IN_CLASS`] — and only a language with neither falls back to `nowhere`.

    A CONSTRUCTION takes two of the three: its declaration is a type, planted
    in the caller's own file or nowhere. `None` asks for the site to be put
    back untouched — reaching a sibling module bare differs per language, and
    the two laws that matter need neither.
    """
    kind = ROTATION[number % len(ROTATION)]
    if shape == "construction":
        if language not in TYPES:
            return None
        return None if kind == "other_file" else kind
    if kind == "other_file" and language not in ELSEWHERE:
        return "nowhere"
    if kind == "same_file" and LANGUAGES[language][1] is None and language not in IN_CLASS:
        return "nowhere"
    return kind


def place(kind, fill, language, snippet, where, bins, closes=None, shape="call"):
    """File one fresh name under the probe it belongs to.

    `closes` is the line that ends the class the call sits in, for the two
    languages whose `same_file` is a static member of that class. `None`
    everywhere else, and for a call in one of those two that sits in no class
    this harness can plant in — the probe is then dropped, not counted.
    """
    if kind == "same_file" and shape == "construction":
        # C++ needs the type COMPLETE before it is used, and the top of the
        # file is the only place that is always before; `imports` is what this
        # harness prepends. Everywhere else the end of the file is a
        # declaration in the module's own scope.
        where_to = "imports" if language == "cpp" else "tail"
        bins[where_to].append(TYPES[language].format(**fill))
        return True
    if kind == "same_file":
        return place_same_file(fill, language, snippet, bins, closes)
    if kind != "other_file":
        return True
    return place_elsewhere(fill, language, snippet, where, bins)


def place_same_file(fill, language, snippet, bins, closes):
    """The caller's own file: its tail, or the class the call sits in."""
    if language not in IN_CLASS:
        bins["tail"].append(snippet.format(**fill))
        return True
    if closes is None:
        return False
    bins["inserts"].append((closes, IN_CLASS[language].format(**fill)))
    return True


def place_elsewhere(fill, language, snippet, where, bins):
    """A sibling module, plus whatever the caller must say to reach it."""
    _, header_ext, declare, importer, per_name = ELSEWHERE[language]
    shape = WRAPPED_MEMBER.get(language, snippet)
    if language in WRAPPED:
        bins["bodies"].append((bins["package"], shape.format(**fill)))
    else:
        bins["bodies"].append(shape.format(**fill))
    if header_ext:
        bins["headers"].append(declare.format(**fill))
    if not importer:
        return True  # same package: nothing to say at the call site
    prefix = f"{bins['package']}." if bins.get("package") else ""
    if per_name:
        bins["imports"].append(importer.format(where=where, package=prefix, **fill))
    elif not bins["imports"]:
        bins["imports"].append(importer.format(package=prefix))
    return True


def enclosing_types(report):
    """`file -> [(start, end)]` for every type a static member may be planted in.

    Sorted by start line, so the LAST span containing a call is the nearest
    enclosing type — a nested class, where there is one.
    """
    spans = {}
    for entity in report["entities"]:
        if entity.get("type") not in HOLDS_A_STATIC:
            continue
        end = entity.get("end_line")
        if not end:
            continue
        spans.setdefault(entity["file_path"], []).append((entity["line_number"], end))
    for found in spans.values():
        found.sort()
    return spans


def closing_line_of(spans, relative, line):
    """The line that ends the innermost planted-in type around `line`."""
    nearest = None
    for start, end in spans.get(relative, ()):
        if start <= line <= end:
            nearest = end
    return nearest


def twist_one(lines, number, site, language, snippet, where, bins, spans):
    """Rewrite one call site and file its fresh name, or leave it untouched.

    `None` when the site cannot take a probe. The undo renames THIS name back,
    never the whole line: two probes can sit on one line — `add(p, new
    JsonPrimitive(v))` is two — and restoring the original wiped the rewrite
    the other one had already made and staged, leaving seven probes whose
    declaration was planted and whose call site no longer existed.
    """
    fresh = f"{PREFIX}{number}"
    shape = rewrite_call(lines, site["line"], site["name"], fresh)
    if not shape:
        return None
    index = site["line"] - 1
    passed = arguments_passed(lines, index, fresh)
    kind = probe_of(number, language, shape) if passed is not None else None
    closes = closing_line_of(spans, site["file"], site["line"])
    fill = filling(language, fresh, passed or 0)
    if kind is not None and place(kind, fill, language, snippet, where, bins, closes, shape):
        return {**site, "fresh": fresh, "probe": kind}
    lines[index] = lines[index].replace(fresh, site["name"], 1)
    return None


def plant(tree, sites, snippet, language, spans):
    """Rewrite every chosen call site and put each fresh name where it belongs.

    All the probes live in ONE mutated tree and ONE re-analysis, which is safe
    because each name is unique: no probe can be mistaken for another.
    """
    by_file, applied = {}, []
    for number, site in enumerate(sites):
        by_file.setdefault(site["file"], []).append((number, site))
    for relative, entries in by_file.items():
        path = os.path.join(tree, relative)
        with open(path, encoding="utf-8", errors="replace") as handle:
            lines = handle.readlines()
        bins = {
            "tail": [],
            "bodies": [],
            "headers": [],
            "imports": [],
            "inserts": [],
            "package": package_of(lines, language),
        }
        where = python_import(tree, relative) if language == "python" else MODULE
        # STAGED, not applied. A file whose sibling cannot be written is put
        # back untouched below, and a probe in a file that was never written
        # is a probe that does not exist — counting it as applied made muundo
        # answer for 101 names nobody had written down, all of them in C#
        # files that declare no namespace.
        staged = [
            probe
            for number, site in entries
            if (probe := twist_one(lines, number, site, language, snippet, where, bins, spans))
        ]
        if bins["bodies"] and not write_sibling(tree, relative, language, bins["bodies"], bins["headers"]):
            continue
        # DESCENDING, so an insertion never moves a line a later one names.
        for at, text in sorted(bins["inserts"], reverse=True):
            lines.insert(at - 1, text)
        with open(path, "w", encoding="utf-8") as handle:
            handle.writelines(bins["imports"] + spliced(lines, bins["tail"], language))
        applied.extend(staged)
    flush_wrapped()
    return applied


def verdict(probe, edges_by_callee):
    """What became of one probe: `held`, `broke`, or `vanished`."""
    resolutions = edges_by_callee.get(probe["fresh"], [])
    if not resolutions:
        return "vanished"
    in_tree = any(r == "in_tree" for r in resolutions)
    if probe["probe"] in ("same_file", "other_file"):
        return "held" if in_tree else "broke"
    return "broke" if in_tree else "held"


def edges_by_fresh_name(report):
    """Every resolution muundo gave to each probe name."""
    found = {}
    for edge in report["call_edges"]:
        leaf = edge["callee"].split("::")[-1]
        if leaf.startswith(PREFIX):
            found.setdefault(leaf, []).append(edge.get("resolution"))
    return found


def measure(binary, source, work, language, limit):
    """Twist one tree once and judge every probe in it."""
    extensions, snippet = LANGUAGES[language]
    base = analyse(binary, source)
    sites = bare_call_sites(base, extensions, language)[:limit]
    if os.path.exists(work):
        shutil.rmtree(work)
    shutil.copytree(source, work, symlinks=True)
    applied = plant(work, sites, snippet, language, enclosing_types(base))
    found = edges_by_fresh_name(analyse(binary, work))

    results = {kind: {} for kind in ROTATION}
    broke, gone = [], []
    for probe in applied:
        answer = verdict(probe, found)
        bucket = results[probe["probe"]]
        bucket[answer] = bucket.get(answer, 0) + 1
        if answer in ("broke", "vanished"):
            (broke if answer == "broke" else gone).append(
                {
                    "file": probe["file"],
                    "line": probe["line"],
                    "was": probe["name"],
                    "probe": probe["probe"],
                    "said": found.get(probe["fresh"]),
                }
            )
    return {
        "language": language,
        "call_sites_seen": len(sites),
        "probes_applied": len(applied),
        **results,
        "broke_sample": broke[:8],
        "vanished_sample": gone[:8],
        "applied_names": [{"fresh": p["fresh"], "probe": p["probe"]} for p in applied],
    }


def member_target(edge, spans, extensions, language):
    """The method one call reached, when it is one this harness can twist.

    `None` for everything else, and each refusal is its own reason:

    * not resolved, or a callee with fewer than two `::` — not a member;
    * a file this language does not own;
    * a declaration with no recorded end, which cannot be planted beside;
    * a target that is not a `method`. Two `::` also describe a namespaced free
      function and a function nested in another, and planting a class method
      beside one of those failed 118 of 120 TypeScript probes;
    * a method written OUTSIDE its type's body, which C++ allows. A sibling
      planted beside an out-of-line definition lands at file scope as a free
      function while the call still says `Type::…`.
    """
    if edge.get("resolution") != "in_tree" or edge["callee"].count("::") < 2:
        return None
    if not any(edge["file_path"].endswith(ext) for ext in extensions):
        return None
    target = spans.get(edge["callee"])
    if target is None or not target.get("end_line") or target.get("type") != "method":
        return None
    return target if inside_its_type(target, spans, language) else None


def owner_kind_of(target, spans):
    """What kind of declaration holds this member — a class, or an interface?

    A TYPE holds SIGNATURES. Planting `m() { return 0; }` in
    `type KyRequest = { clone: () => … }` is not TypeScript at all, and the
    file stopped parsing from there on — invisible until the written-type rule
    made those call sites reachable and 20 probes failed at once.
    """
    owner = spans.get(target["qualified_name"].rsplit("::", 1)[0])
    return (owner or {}).get("type", "class")


def member_sites(report, extensions, language):
    """Calls that resolved to a MEMBER, and the member they resolved to.

    A bare call is the easy half of the population: in Rust and C++ most calls
    are written `recv.m()` or `A::m()`, and those are the ones that need a
    receiver's type to be tracked. The twist here plants a SIBLING beside the
    member the call already reached, so the probe asks the same machinery the
    same question with a name nothing else can answer.
    """
    spans = {e["qualified_name"]: e for e in report["entities"]}
    declared = declaration_lines(report)
    seen, sites = set(), []
    for edge in report["call_edges"]:
        target = member_target(edge, spans, extensions, language)
        if target is None:
            continue
        name = edge["callee"].split("::")[-1]
        key = (edge["file_path"], edge["line_number"], name)
        if key in seen or key in declared or not name.isidentifier():
            continue
        seen.add(key)
        sites.append(
            {
                "file": edge["file_path"],
                "line": edge["line_number"],
                "name": name,
                "owner_file": target["file_path"],
                "owner_line": target["line_number"],
                "owner_end": target["end_line"],
                "owner_kind": owner_kind_of(target, spans),
            }
        )
    return sites


def inside_its_type(target, spans, language):
    """Can a sibling planted after this member land in the same scope?

    The check exists for ONE risk: C++ lets a method be defined outside its
    class (`void Type::m() {…}` at file scope), and a sibling planted beside
    that lands as a free function while the call still says `Type::…`.

    **Rust is exempt, and skipping that was the harness's own blind spot.** A
    Rust method lives in an `impl` block, which is not the type's span, so the
    containment test refused 43 of 46 candidates and the member probe covered
    almost nothing there. An `impl` block is always the right scope, and
    anything Rust writes outside one is a free function that `type == "method"`
    has already excluded.
    """
    if language in ("rust", "go"):
        return True
    owner = spans.get(target["qualified_name"].rsplit("::", 1)[0])
    if owner is None or owner["file_path"] != target["file_path"]:
        return False
    return (
        owner["line_number"]
        <= target["line_number"]
        <= (owner.get("end_line") or owner["line_number"])
    )


def indent_of(line):
    """The leading whitespace of a line, so a planted sibling lines up."""
    return line[: len(line) - len(line.lstrip())]


def plant_members(tree, sites, language):
    """Rename each call and plant a sibling beside the member it reached.

    Every edit is collected first and applied from the BOTTOM of each file up,
    because inserting a sibling moves every line below it and a call site lower
    down would otherwise be renamed on the wrong line.
    """
    edits, applied = {}, []
    for number, site in enumerate(sites):
        fresh = f"{PREFIX}{number}"
        # A call reaching ANOTHER file bare does so through an import naming the
        # OLD name — Java's `import static …GsonBuilder.newImmutableList`. The
        # rename breaks that binding, so muundo answering `undetermined` would
        # be right and the probe would be measuring its own rewrite.
        kind = "call" if site["owner_file"] == site["file"] else "qualified_call"
        # The call's own file is read now, not when the sibling is planted: the
        # two live in different files, and the declaration has to take what
        # this call passes.
        passed = count_in_file(tree, site["file"], site["line"], site["name"])
        if passed is None:
            continue
        edits.setdefault(site["file"], []).append((kind, site["line"], site["name"], fresh))
        edits.setdefault(site["owner_file"], []).append(
            ("member", site["owner_end"], site["owner_line"], fresh, site["owner_kind"], passed)
        )
        applied.append({**site, "fresh": fresh, "probe": "member"})
    for relative, changes in edits.items():
        path = os.path.join(tree, relative)
        with open(path, encoding="utf-8", errors="replace") as handle:
            lines = handle.readlines()
        kept = apply_member_edits(lines, changes, language)
        with open(path, "w", encoding="utf-8") as handle:
            handle.writelines(lines)
        applied = [a for a in applied if a["fresh"] not in kept]
    return applied


def apply_member_edits(lines, changes, language):
    """Apply one file's edits bottom-up; return the names that did NOT apply.

    Bottom-up because inserting a sibling moves every line below it, and a call
    site lower down would otherwise be renamed on the wrong line.
    """
    failed = set()
    for change in sorted(changes, key=lambda c: -c[1]):
        kind, anchor, extra = change[0], change[1], change[2]
        fresh = change[3]
        applied = (
            apply_call_edit(lines, kind, anchor, extra, fresh)
            if kind in ("call", "qualified_call")
            else insert_sibling(
                lines, anchor, extra, filling(language, fresh, change[5]),
                shape_for(language, change[4]),
            )
        )
        if not applied:
            failed.add(fresh)
    return failed


def shape_for(language, owner_kind):
    """The member a container of that kind accepts.

    A class takes an implementation; an INTERFACE or a type alias takes a
    SIGNATURE, and writing a body into one is not the language at all.
    """
    if owner_kind in ("interface", "trait") and language in SIGNATURES:
        return SIGNATURES[language]
    return MEMBERS[language]


def apply_call_edit(lines, kind, anchor, name, fresh):
    """Rename one call, refusing a cross-file one that is written BARE.

    Such a call reaches the other file through an import naming the OLD name —
    Java's `import static …GsonBuilder.newImmutableList`. The rename breaks that
    binding, so the probe would be measuring its own rewrite.
    """
    index = anchor - 1
    if kind == "qualified_call" and 0 <= index < len(lines):
        if not re.search(rf"[.:>]\s*{re.escape(name)}\b\s*\(", lines[index]):
            return False
    return rewrite_call(lines, anchor, name, fresh, qualified=True)


def insert_sibling(lines, anchor, signature_line, fill, shape):
    """Plant a member beside the one whose signature is at `signature_line`."""
    signature = signature_line - 1
    if not 0 <= signature < len(lines) or not 0 <= anchor <= len(lines):
        return False
    receiver = GO_RECEIVER.match(lines[signature])
    if "{recv}" in shape and receiver is None:
        return False  # a Go method whose receiver this cannot read
    text = shape.format(recv=receiver.group(1) if receiver else "", **fill)
    pad = indent_of(lines[signature])
    lines.insert(anchor, "".join(pad + part + "\n" for part in text.splitlines()))
    return True


def without_chained_sites(tree, sites):
    """Drop a site whose RECEIVER is another chosen site on the same line.

    `JsonParser.parseString(json).getAsJsonArray()` holds two. Renaming both
    plants a first link that returns `int` and then asks the second link to be
    found on the type the first one used to return — a program the language
    rejects, so `undetermined` is the right answer and the probe would be
    measuring its own edit.
    """
    files = {}
    blocks = {}
    for site in sites:
        lines = files.setdefault(site["file"], read_lines(tree, site["file"]))
        blocks.setdefault((site["file"], chain_anchor(lines, site["line"])), []).append(site)
    dropped = set()
    for (relative, anchor), group in blocks.items():
        if len(group) < 2:
            continue
        last = max(s["line"] for s in group)
        text = "".join(files[relative][anchor - 1 : last])
        dropped |= {id(s) for s in group if receives_another(text, s, group)}
    # IN THE ORDER THEY CAME. The caller takes the first N, so re-ordering
    # here would change which sites are measured and not only how many.
    return [s for s in sites if id(s) not in dropped]


def read_lines(tree, relative):
    """One file's lines, or an empty list when it cannot be read."""
    try:
        with open(os.path.join(tree, relative), encoding="utf-8", errors="replace") as handle:
            return handle.readlines()
    except OSError:
        return []


def chain_anchor(lines, line):
    """The first line of the chain this one continues.

    A fluent chain is written down the page — `new GsonBuilder()` on one line
    and `.create()` three lines below — and each link is its own site. A line
    that starts with `.` continues the one above it.
    """
    at = line
    while 1 < at <= len(lines) and lines[at - 1].lstrip().startswith("."):
        at -= 1
    return at


def receives_another(text, site, group):
    """Is one of the other chosen names called inside this site's receiver?"""
    at = text.find(site["name"] + "(")
    if at < 0:
        at = text.find(site["name"])
    if at < 0:
        return False
    before = text[:at]
    return any(
        other is not site and re.search(rf"\b{re.escape(other['name'])}\s*\(", before)
        for other in group
    )


def measure_members(binary, source, work, language, limit):
    """Twist the member calls of one tree and judge every probe in it."""
    base = analyse(binary, source)
    extensions, _ = LANGUAGES[language]
    sites = without_chained_sites(source, member_sites(base, extensions, language))[:limit]
    if os.path.exists(work):
        shutil.rmtree(work)
    shutil.copytree(source, work, symlinks=True)
    applied = plant_members(work, sites, language)
    found = edges_by_fresh_name(analyse(binary, work))
    tally, broke, gone = {}, [], []
    for probe in applied:
        answer = "held" if any(r == "in_tree" for r in found.get(probe["fresh"], [])) else (
            "vanished" if not found.get(probe["fresh"]) else "broke"
        )
        tally[answer] = tally.get(answer, 0) + 1
        if answer != "held":
            (broke if answer == "broke" else gone).append(
                {"file": probe["file"], "line": probe["line"], "was": probe["name"],
                 "owner": probe["owner_file"], "said": found.get(probe["fresh"])}
            )
    return {
        "language": language,
        "kind": "member",
        "call_sites_seen": len(sites),
        "probes_applied": len(applied),
        "member": tally,
        "broke_sample": broke[:8],
        "vanished_sample": gone[:8],
        "applied_names": [{"fresh": p["fresh"], "probe": p["probe"]} for p in applied],
    }


def main():
    """Probe one tree and print the result as JSON."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tree")
    parser.add_argument("--lang", required=True, choices=sorted(LANGUAGES))
    parser.add_argument("--bin", default="./target/release/muundo")
    parser.add_argument("--work", default=None, help="where to put the twisted copy")
    parser.add_argument("--limit", type=int, default=60)
    parser.add_argument("--kind", default="bare", choices=("bare", "member"))
    args = parser.parse_args()

    source = os.path.abspath(args.tree)
    work = os.path.abspath(args.work or f"{source}-probed")
    binary = os.path.abspath(args.bin)
    if args.kind == "member":
        if args.lang not in MEMBERS:
            raise SystemExit(f"no member shape for {args.lang}")
        result = measure_members(binary, source, work, args.lang, args.limit)
    else:
        result = measure(binary, source, work, args.lang, args.limit)
    json.dump(result, sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main()
