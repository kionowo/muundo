#!/usr/bin/env python3
"""Are the Kotlin call edges right? The compiler is the oracle, through its own
bytecode.

Kotlin has no reusable binder the way javac and Roslyn do, and no checker the
way TypeScript does. What it has is a compiler that writes down, for every call
it compiled, the method it reaches and the source line it was written on:
`kotlinc` keeps a `LineNumberTable` and a `SourceFile` in each class, and
`javap -c -l -p` prints them.

    kotlinc <sources> -d <classes>
    scripts/corpus_kotlin.py <tree> --classes <classes>

# What each call expects of muundo

| where the class files put the target | what muundo should say |
|---|---|
| a method compiled from this tree | `in_tree`, at that declaration |
| anything else — the standard library, a jar | `outside` |

# What the bytecode writes and the source does not

Kotlin compiles a property read into a `getX()` call, a parameter check into
`Intrinsics.checkNotNullParameter`, and a `when` into a table switch. A call
site whose SOURCE LINE writes no `name(` at all is counted as `desugared`, by
the same rule the Rust and C++ harnesses use — see `corpus_rust.writes_a_call`.

A method's declaration line is the FIRST line of its line-number table, which
is its first statement and not its signature. muundo names a declaration's
whole span, and the comparison is by span, so the two meet.
"""

import argparse
import json
import os
import re
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import corpus_rust as ir  # noqa: E402  (the path is set just above)

# `Compiled from "Parser.kt"`
SOURCE = re.compile(r'^Compiled from "([^"]+)"')
# `public final class com.beust.klaxon.JsonObject ...` / `interface x.Y ...`
DECLARES = re.compile(r"^[\w ]*\b(?:class|interface|enum)\s+([\w.$]+)")
# `  public final void foo(java.lang.String);`
# A LOOKAHEAD, not a consumed character: `[^ ]` ate the `c` of a constructor
# written with no modifier — `  com.squareup.AnnotationSpec(…);`, which is how
# javap prints Kotlin's synthetic constructors — and `om.squareup.AnnotationSpec`
# was never the class, so every call to one was filed outside the tree.
MEMBER = re.compile(r"^  (?=[^ ]).*?([\w.$<>-]+)\([^)]*\)(?: throws [^;]+)?;\s*$")
DESCRIPTOR = re.compile(r"^\s+descriptor:\s+(\S+)")
# `      12: invokeinterface #48,  2  // InterfaceMethod java/lang/Appendable.append:(…)…`
INVOKE = re.compile(
    r"^\s+(\d+): invoke\w+\s+#\d+.*?//\s*(?:Interface)?Method\s+(.+?):(\S+)"
)
# `      line 12: 0`
LINE = re.compile(r"^\s+line (\d+): (\d+)$")


def run(args):
    """A command, its output, and a failure that names the command."""
    done = subprocess.run(args, capture_output=True, text=True, timeout=5400)
    if done.returncode != 0:
        raise RuntimeError(f"{args[0]} exited {done.returncode}: {done.stderr[-400:]}")
    return done.stdout


def class_names(classes):
    """Every compiled class, as javap wants it named."""
    found = []
    for directory, _, files in os.walk(classes):
        for name in files:
            if not name.endswith(".class"):
                continue
            at = os.path.relpath(os.path.join(directory, name), classes)
            found.append(at[: -len(".class")].replace(os.sep, "."))
    return sorted(found)


def disassembled(classes, javap):
    """`javap -c -l -p` over every class at once."""
    names = class_names(classes)
    if not names:
        raise RuntimeError(f"no .class under {classes}")
    return run([javap, "-p", "-c", "-l", "-s", "-cp", classes] + names)


def member_name(written, owner):
    """A constructor is spelled like its class in a javap listing, `<init>` in the
    bytecode that calls it — so the two would never meet under one name."""
    if written in {owner, owner.rsplit(".", 1)[-1] if owner else None}:
        return "<init>"
    return written


def one_invoke(found, owner):
    """`(offset, owner, name, descriptor)` from one invoke instruction.

    The comment names the target as `owner.name:descriptor`; an unqualified one
    is a call inside the class being read.
    """
    qualified = found.group(2).replace("/", ".")
    if "." in qualified:
        target_owner, name = qualified.rsplit(".", 1)
    else:
        target_owner, name = owner, qualified
    return int(found.group(1)), target_owner, name.strip('"'), found.group(3)



def read(text):
    """Read JVM identities (owner, name, descriptor), never collapse overloads."""
    declarations, sites = {}, []
    source = owner = method = descriptor = None
    lines_at, invokes = [], []

    def close():
        """File the method just read: its identity, and every call it makes."""
        if method is None:
            return
        if descriptor is None:
            raise ValueError("javap listing has no descriptor; invoke javap with -s")
        declarations[(owner, method, descriptor)] = (
            source, lines_at[0][1] if lines_at else None)
        if written_by_the_compiler(method, descriptor):
            return
        for offset, target_owner, name, signature in invokes:
            at = [line for off, line in lines_at if off <= offset]
            if at:
                sites.append((source, at[-1], name, target_owner, signature))

    for row in text.splitlines():
        if (found := SOURCE.match(row)) is not None:
            close()
            source, owner, method, descriptor = found.group(1), None, None, None
            lines_at, invokes = [], []
        elif (found := DECLARES.match(row)) is not None and row.endswith("{"):
            owner = found.group(1)
        elif row.strip() == "static {};":
            close()
            method = descriptor = None
            lines_at, invokes = [], []
        elif (found := MEMBER.match(row)) is not None:
            close()
            method = member_name(found.group(1), owner)
            descriptor, lines_at, invokes = None, [], []
        elif (found := DESCRIPTOR.match(row)) is not None:
            descriptor = found.group(1)
        elif (found := INVOKE.match(row)) is not None:
            invokes.append(one_invoke(found, owner))
        elif (found := LINE.match(row)) is not None:
            lines_at.append((int(found.group(2)), int(found.group(1))))
    close()
    return declarations, sites


def written_by_the_compiler(method, descriptor):
    """Is this method kotlinc's own, whose calls the source never wrote?

    A `$default` BRIDGE: kotlinc writes `isOneOf$default(…)` beside every
    function with a default argument, and its one call to `isOneOf` carries
    the DECLARATION's line. A data class's `copy` and `componentN`: `copy`
    constructing the class is filed on the class's own line. A constructor's
    default-argument bridge, whose descriptor ends with a
    `DefaultConstructorMarker`.
    """
    return (method.endswith("$default")
            or method == "copy"
            or re.fullmatch(r"component\d+", method) is not None
            or "DefaultConstructorMarker" in descriptor)


def maven_jars(coordinates, where):
    """Each `group:artifact:version` as a jar under `where`, fetched from Maven
    Central when it is not there yet."""
    os.makedirs(where, exist_ok=True)
    jars = []
    for coordinate in coordinates:
        group, artifact, version = coordinate.split(":")
        jar = os.path.join(where, f"{artifact}-{version}.jar")
        if not os.path.exists(jar):
            url = (f"https://repo1.maven.org/maven2/{group.replace('.', '/')}/{artifact}/"
                   f"{version}/{artifact}-{version}.jar")
            run(["curl", "-fsSL", "-o", jar, url])
        jars.append(jar)
    return jars


def compile_classes(tree, classes, common=(), args=(), jars=()):
    """Compile every `.kt` and `.java` under `tree` into `classes`.

    `common` names the multiplatform source sets — `commonMain` — whose
    `expect` declarations the platform's `actual`s complete: kotlinc reads them
    with `-Xmulti-platform` and `-Xcommon-sources`.
    """
    sources = [os.path.join(d, f) for d, _, files in os.walk(tree) for f in files
               if f.endswith((".kt", ".java"))]
    common_files = [f for f in sources
                    if any(f.startswith(os.path.join(tree, c) + os.sep) for c in common)]
    flags = list(args)
    if common_files:
        flags += ["-Xmulti-platform", "-Xexpect-actual-classes",
                  "-Xcommon-sources=" + ",".join(common_files)]
    if jars:
        flags += ["-cp", os.pathsep.join(jars)]
    os.makedirs(classes, exist_ok=True)
    run(["kotlinc", *flags, "-nowarn", "-d", classes, *sorted(sources)])


def source_paths(root):
    """`Parser.kt -> src/…/Parser.kt`, for the base names that are unique."""
    seen = {}
    for directory, subdirs, files in os.walk(root):
        subdirs[:] = [d for d in subdirs if not d.startswith(".") and d != "build"]
        for name in files:
            if not name.endswith(".kt"):
                continue
            seen.setdefault(name, []).append(
                os.path.relpath(os.path.join(directory, name), root)
            )
    return {name: paths[0] for name, paths in seen.items() if len(paths) == 1}


def oracle_edges(root, classes, javap, diagnostics=None):
    """Source-named bytecode calls; publish every source-filter exclusion."""
    declarations, sites = read(disassembled(classes, javap))
    paths = source_paths(root)
    written = ir.read_sources(root, {(path, 1) for path in paths.values()})
    stats = {"bytecode_calls_with_lines": len(sites), "source_unmapped": 0,
             "not_source_named": 0}
    found = {}
    for source, line, name, owner, descriptor in sites:
        here = paths.get(source)
        if here is None:
            stats["source_unmapped"] += 1
            continue
        wrote = owner.rsplit(".", 1)[-1].rsplit("$", 1)[-1] if name == "<init>" else name
        if not source_writes(written, here, line, wrote):
            stats["not_source_named"] += 1
            continue
        answer = answer_of(declarations, paths, owner, name, descriptor)
        found.setdefault((here, line, wrote), set()).add(answer)
    if diagnostics is not None:
        diagnostics.update(stats)
    return found


def answer_of(declarations, paths, owner, name, descriptor):
    """What one bytecode target is, in the protocol's words."""
    target = declarations.get((owner, name, descriptor))
    if target is None and name.endswith("$default"):
        # `c.copy(nullable = false)` CALLS THE BRIDGE, and the bridge is the
        # function it stands beside: the one declaration of that name the
        # owner has, where there is one.
        target = the_bridged(declarations, owner, name[: -len("$default")])
        if target is None:
            return ("unknown",)
    if target is None:
        return ("outside",)
    if target[1] is None or paths.get(target[0]) is None:
        return ("unknown",)
    return ("in_tree", paths[target[0]], target[1])


def the_bridged(declarations, owner, name):
    """The one declaration of that name the owner has, else None."""
    own = [v for (o, n, _), v in declarations.items() if o == owner and n == name]
    return own[0] if len(own) == 1 else None


def source_writes(written, path, line, name):
    """Does the source line write THIS name?

    Kotlin compiles a property read into `getX()`, a parameter check into
    `Intrinsics.checkNotNullParameter`, an `==` into `Intrinsics.areEqual`.
    The shared rule — does this line write ANY call — excuses none of those,
    because the line usually writes a real call as well: 614 of klaxon's 1 589
    sites. The name is part of this harness's key, so it can ask the sharper
    question and this one can.
    """
    lines = written.get(path)
    if lines is None or not 0 < line <= len(lines):
        return False
    # FOLLOWED BY ITS ARGUMENTS — `(`, or `{` for a trailing lambda, which is
    # how Kotlin writes `list.map { … }`. A property read compiles to `getX()`
    # and to a name with neither: `if (klass.isArray)` calls nothing the
    # source wrote.
    return re.search(rf"\b{re.escape(name)}\s*[({{]", lines[line - 1]) is not None


def main():
    """Measure one Kotlin tree against its own class files."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tree")
    parser.add_argument("--classes", required=True, help="where kotlinc wrote them")
    parser.add_argument("--bin", default="./target/release/muundo")
    parser.add_argument("--lsp", default=None, help="ask this language server too")
    parser.add_argument("--javap", default="javap")
    args = parser.parse_args()

    root = os.path.realpath(args.tree)
    oracle = oracle_edges(root, os.path.realpath(args.classes), args.javap)
    said, declarations = ir.muundo_answer(
        os.path.abspath(args.bin), root, args.lsp, by_name=True
    )
    found = ir.compare(oracle, said, ir.read_sources(root, oracle), declarations)

    counts = {name: len(rows) for name, rows in found.items()}
    judged = counts["agreed"] + counts["wrong_class"] + counts["wrong_target"]
    unplaced = counts["honest"] + counts["wrong_class"] + counts["wrong_target"]
    json.dump(
        {
            "call_sites_in_bytecode": len(oracle),
            "call_sites_muundo": len(said),
            **counts,
            "precision": round(counts["agreed"] / judged, 4) if judged else None,
            "honesty": round(counts["honest"] / unplaced, 4) if unplaced else None,
            "wrong_class_sample": found["wrong_class"][:6],
            "wrong_target_sample": found["wrong_target"][:6],
            "missing_sample": found["missing"][:4],
        },
        sys.stdout,
        indent=1,
    )
    print()


if __name__ == "__main__":
    main()
