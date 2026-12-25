#!/usr/bin/env python3
"""The same call, written in every language: which ones does muundo place?

Every other harness here measures ONE language against its own compiler. This
one asks a different question — the one that finds missing rules rather than
counting them.

A call graph has a small number of SHAPES: a receiver whose type the source
writes, a chain through a declared return type, a member declared on a base
type, an overload told apart by what receives its result. Each exists in every
language and is spelled differently in each. Where muundo places a shape in one
language and not in another, the difference is never the language: it is a rule
read in one grammar and not in the other.

    scripts/corpus_shapes.py [--bin PATH] [--shape NAME]

Prints a matrix, shape by language. `ok` means muundo named the declaration the
shape is about; `-` means the shape has no counterpart in that language.

# Why this and not more corpora

A corpus says HOW MUCH is missed. This says WHAT. Ada's declared-result-type
rule was found exactly this way: the same fragment resolved in Java and not in
Ada, and the evidence — `L : constant Logger` against a static import — turned
out to be the same fact written twice, read once.
"""

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile

# Per shape, per language: the files to write, and the qualified name muundo
# must land on. A language absent from a shape does not have it, and a language
# may override `reaches` with its own key — a qualified name is spelled per
# language, and Python writes `deep.py::work` where Java writes `Deep::work`.
SHAPES = {
    "written_type": {
        "reaches": "Inner::deep",
        "java": {
            "Inner.java": "package p;\npublic class Inner { public int deep() { return 1; } }\n",
            "Other.java": "package p;\npublic class Other { public int deep() { return 2; } }\n",
            "Use.java": "package p;\npublic class Use { int go(Inner given) { return given.deep(); } }\n",
        },
        "csharp": {
            "Inner.cs": "namespace p { public class Inner { public int deep() { return 1; } } }\n",
            "Other.cs": "namespace p { public class Other { public int deep() { return 2; } } }\n",
            "Use.cs": "namespace p { public class Use { int go(Inner given) { return given.deep(); } } }\n",
        },
        "rust": {
            "a.rs": "pub struct Inner;\nimpl Inner { pub fn deep(&self) -> i32 { 1 } }\n"
                    "pub struct Other;\nimpl Other { pub fn deep(&self) -> i32 { 2 } }\n"
                    "pub fn go(given: &Inner) -> i32 { given.deep() }\n",
        },
        "go": {
            "a.go": "package main\n\ntype Inner struct{}\n\nfunc (i Inner) deep() int { return 1 }\n\n"
                    "type Other struct{}\n\nfunc (o Other) deep() int { return 2 }\n\n"
                    "func Go(given Inner) int { return given.deep() }\n",
        },
        "typescript": {
            "a.ts": "export class Inner { deep(): number { return 1; } }\n"
                    "export class Other { deep(): number { return 2; } }\n"
                    "export function go(given: Inner): number { return given.deep(); }\n",
        },
        "python": {
            "inner.py": "class Inner:\n    def deep(self):\n        return 1\n",
            "other.py": "class Other:\n    def deep(self):\n        return 2\n",
            "use.py": "from inner import Inner\nfrom other import Other\n\n\n"
                      "def go(given: Inner):\n    return given.deep()\n",
        },
        "cpp": {
            "a.cpp": "struct Inner { int deep() { return 1; } };\n"
                     "struct Other { int deep() { return 2; } };\n"
                     "int go(Inner given) { return given.deep(); }\n",
        },
        "ada": {
            "inner.ads": "package Inner is\n   type T is tagged private;\n"
                         "   function Deep (X : in T) return Integer;\n"
                         "private\n   type T is tagged null record;\nend Inner;\n",
            "other.ads": "package Other is\n   type T is tagged private;\n"
                         "   function Deep (X : in T) return Integer;\n"
                         "private\n   type T is tagged null record;\nend Other;\n",
            "run.adb": "with Inner;\nprocedure Run is\n   Given : Inner.T;\n"
                       "   N : Integer;\nbegin\n   N := Given.Deep;\nend Run;\n",
        },
    },
    "return_chain": {
        "reaches": "Inner::deep",
        "java": {
            "Inner.java": "package p;\npublic class Inner { public int deep() { return 1; } }\n",
            "Outer.java": "package p;\npublic class Outer { public Inner make() { return new Inner(); } }\n",
            "Use.java": "package p;\npublic class Use { int go(Outer o) { return o.make().deep(); } }\n",
        },
        "csharp": {
            "Inner.cs": "namespace p { public class Inner { public int deep() { return 1; } } }\n",
            "Outer.cs": "namespace p { public class Outer { public Inner make() { return new Inner(); } } }\n",
            "Use.cs": "namespace p { public class Use { int go(Outer o) { return o.make().deep(); } } }\n",
        },
        "rust": {
            "a.rs": "pub struct Inner;\nimpl Inner { pub fn deep(&self) -> i32 { 1 } }\n"
                    "pub struct Outer;\nimpl Outer { pub fn make(&self) -> Inner { Inner } }\n"
                    "pub fn go(o: &Outer) -> i32 { o.make().deep() }\n",
        },
        "go": {
            "a.go": "package main\n\ntype Inner struct{}\n\nfunc (i Inner) deep() int { return 1 }\n\n"
                    "type Outer struct{}\n\nfunc (o Outer) make() Inner { return Inner{} }\n\n"
                    "func Go(o Outer) int { return o.make().deep() }\n",
        },
        "typescript": {
            "a.ts": "export class Inner { deep(): number { return 1; } }\n"
                    "export class Outer { make(): Inner { return new Inner(); } }\n"
                    "export function go(o: Outer): number { return o.make().deep(); }\n",
        },
        "python": {
            "a.py": "class Inner:\n    def deep(self):\n        return 1\n\n\n"
                    "class Outer:\n    def make(self) -> Inner:\n        return Inner()\n\n\n"
                    "def go(o: Outer):\n    return o.make().deep()\n",
        },
        "cpp": {
            "a.cpp": "struct Inner { int deep() { return 1; } };\n"
                     "struct Outer { Inner make() { return Inner(); } };\n"
                     "int go(Outer o) { return o.make().deep(); }\n",
        },
        "ada": {
            "inner.ads": "package Inner is\n   type T is tagged private;\n"
                         "   function Deep (X : in T) return Integer;\n"
                         "private\n   type T is tagged null record;\nend Inner;\n",
            "outer.ads": "with Inner;\npackage Outer is\n   type T is tagged private;\n"
                         "   function Make (X : in T) return Inner.T;\n"
                         "private\n   type T is tagged null record;\nend Outer;\n",
            "run.adb": "with Outer; with Inner;\nprocedure Run is\n   O : Outer.T;\n"
                       "   N : Integer;\nbegin\n   N := Inner.Deep (Outer.Make (O));\nend Run;\n",
        },
    },
    "base_member": {
        "reaches": "Parent::describe",
        "java": {
            "Parent.java": "package p;\npublic class Parent { public int describe() { return 1; } }\n",
            "Child.java": "package p;\npublic class Child extends Parent { public int other() { return 2; } }\n",
            "Use.java": "package p;\npublic class Use { int go(Child c) { return c.describe(); } }\n",
        },
        "csharp": {
            "Parent.cs": "namespace p { public class Parent { public int describe() { return 1; } } }\n",
            "Child.cs": "namespace p { public class Child : Parent { public int other() { return 2; } } }\n",
            "Use.cs": "namespace p { public class Use { int go(Child c) { return c.describe(); } } }\n",
        },
        "typescript": {
            "a.ts": "export class Parent { describe(): number { return 1; } }\n"
                    "export class Child extends Parent { other(): number { return 2; } }\n"
                    "export function go(c: Child): number { return c.describe(); }\n",
        },
        "python": {
            "a.py": "class Parent:\n    def describe(self):\n        return 1\n\n\n"
                    "class Child(Parent):\n    def other(self):\n        return 2\n\n\n"
                    "def go(c: Child):\n    return c.describe()\n",
        },
        "cpp": {
            "a.cpp": "struct Parent { int describe() { return 1; } };\n"
                     "struct Child : Parent { int other() { return 2; } };\n"
                     "int go(Child c) { return c.describe(); }\n",
        },
        "ada": {
            "parent.ads": "package Parent is\n   type T is tagged private;\n"
                          "   function Describe (X : in T) return Integer;\n"
                          "private\n   type T is tagged null record;\nend Parent;\n",
            "child.ads": "with Parent;\npackage Child is\n"
                         "   type T is new Parent.T with null record;\n"
                         "   function Other (X : in T) return Integer;\nend Child;\n",
            "run.adb": "with Child;\nprocedure Run is\n   C : Child.T;\n   N : Integer;\n"
                       "begin\n   N := C.Describe;\nend Run;\n",
        },
    },
    "result_type": {
        "reaches": "Log::create",
        "java": {
            "Log.java": "package p;\npublic class Log { public static class Logger { }\n"
                        "  public static Logger create(String n) { return new Logger(); } }\n",
            "Files.java": "package p;\npublic class Files { public static class Handle { }\n"
                          "  public static Handle create(String n) { return new Handle(); } }\n",
            "Run.java": "package p;\nimport static p.Log.create;\n"
                        "public class Run { void go() { Log.Logger l = create(\"log\"); } }\n",
        },
        "ada": {
            "my-log.ads": "package My.Log is\n   type Logger is tagged private;\n"
                          "   function Create (Name : in String) return Logger;\n"
                          "private\n   type Logger is tagged null record;\nend My.Log;\n",
            "my-files.ads": "package My.Files is\n   type Handle is tagged private;\n"
                            "   function Create (Name : in String) return Handle;\n"
                            "private\n   type Handle is tagged null record;\nend My.Files;\n",
            "run.adb": "with My.Log; use My.Log;\nwith My.Files; use My.Files;\n"
                       "procedure Run is\n   L : constant Logger := Create (\"log\");\n"
                       "begin\n   null;\nend Run;\n",
        },
    },
    "interface_member": {
        "reaches": "Shape::area",
        "java": {
            "Shape.java": "package p;\npublic interface Shape { int area(); }\n",
            "Use.java": "package p;\npublic class Use { int go(Shape s) { return s.area(); } }\n",
        },
        "csharp": {
            "Shape.cs": "namespace p { public interface Shape { int area(); } }\n",
            "Use.cs": "namespace p { public class Use { int go(Shape s) { return s.area(); } } }\n",
        },
        "rust": {
            "a.rs": "pub trait Shape { fn area(&self) -> i32; }\n"
                    "pub fn go(s: &impl Shape) -> i32 { s.area() }\n",
        },
        "typescript": {
            "a.ts": "export interface Shape { area(): number; }\n"
                    "export function go(s: Shape): number { return s.area(); }\n",
        },
        "go": {
            "a.go": "package main\n\ntype Shape interface{ area() int }\n\n"
                   "func Go(s Shape) int { return s.area() }\n",
        },
        "ada": {
            "shape.ads": "package Shape is\n   type T is interface;\n"
                         "   function Area (X : in T) return Integer is abstract;\nend Shape;\n",
            "run.adb": "with Shape;\nprocedure Run (S : in Shape.T'Class) is\n   N : Integer;\n"
                       "begin\n   N := S.Area;\nend Run;\n",
        },
    },
    "field_type": {
        "reaches": "Inner::deep",
        "java": {
            "Inner.java": "package p;\npublic class Inner { public int deep() { return 1; } }\n",
            "Holder.java": "package p;\npublic class Holder { Inner part;\n"
                           "  int go() { return this.part.deep(); } }\n",
        },
        "csharp": {
            "Inner.cs": "namespace p { public class Inner { public int deep() { return 1; } } }\n",
            "Holder.cs": "namespace p { public class Holder { Inner part;\n"
                         "  int go() { return this.part.deep(); } } }\n",
        },
        "rust": {
            "a.rs": "pub struct Inner;\nimpl Inner { pub fn deep(&self) -> i32 { 1 } }\n"
                    "pub struct Holder { part: Inner }\n"
                    "impl Holder { pub fn go(&self) -> i32 { self.part.deep() } }\n",
        },
        "go": {
            "a.go": "package main\n\ntype Inner struct{}\n\nfunc (i Inner) deep() int { return 1 }\n\n"
                    "type Holder struct{ part Inner }\n\n"
                    "func (h Holder) Go() int { return h.part.deep() }\n",
        },
        "typescript": {
            "a.ts": "export class Inner { deep(): number { return 1; } }\n"
                    "export class Holder { part: Inner;\n"
                    "  go(): number { return this.part.deep(); } }\n",
        },
        "ada": {
            "inner.ads": "package Inner is\n   type T is tagged private;\n"
                         "   function Deep (X : in T) return Integer;\n"
                         "private\n   type T is tagged null record;\nend Inner;\n",
            "holder.ads": "with Inner;\npackage Holder is\n"
                          "   type T is tagged record\n      Part : Inner.T;\n   end record;\n"
                          "   function Go (H : in T) return Integer;\nend Holder;\n",
            "holder.adb": "package body Holder is\n   function Go (H : in T) return Integer is\n"
                          "   begin\n      return H.Part.Deep;\n   end Go;\nend Holder;\n",
        },
    },
    "named_arguments": {
        "reaches": "Lib::apply",
        "java": {
            "Lib.java": "package p;\npublic class Lib { public static int apply(int size, int step) { return 1; } }\n",
            "Run.java": "package p;\nimport static p.Lib.apply;\n"
                        "public class Run { int go() { return apply(1, 2); } }\n",
        },
        "python": {
            "reaches": "lib.py::apply",
            "lib.py": "def apply(size, step):\n    return 1\n",
            "run.py": "from lib import apply\n\n\ndef go():\n    return apply(size=1, step=2)\n",
        },
        "ada": {
            "lib.ads": "package Lib is\n"
                       "   function Apply (Size : in Integer; Step : in Integer) return Integer;\n"
                       "end Lib;\n",
            "run.adb": "with Lib; use Lib;\nprocedure Run is\n   N : Integer;\nbegin\n"
                       "   N := Apply (Size => 1, Step => 2);\nend Run;\n",
        },
    },
    "aliased_namespace": {
        "reaches": "Deep::work",
        "java": {
            "Deep.java": "package p.deep;\npublic class Deep { public static int work() { return 1; } }\n",
            "Run.java": "package p;\nimport p.deep.Deep;\n"
                        "public class Run { int go() { return Deep.work(); } }\n",
        },
        "csharp": {
            "reaches": "Deep.cs::Deep::work",
            "Deep.cs": "namespace p.deep { public class Deep { public static int work() { return 1; } } }\n",
            "Run.cs": "using p.deep;\nnamespace p { public class Run { int go() { return Deep.work(); } } }\n",
        },
        "rust": {
            "reaches": "deep.rs::work",
            "deep.rs": "pub fn work() -> i32 { 1 }\n",
            "main.rs": "mod deep;\nuse crate::deep as shortcut;\n"
                       "pub fn go() -> i32 { shortcut::work() }\n",
        },
        "python": {
            "reaches": "deep.py::work",
            "deep.py": "def work():\n    return 1\n",
            "run.py": "import deep as shortcut\n\n\ndef go():\n    return shortcut.work()\n",
        },
        "ada": {
            "deep.ads": "package Deep is\n   function Work return Integer;\nend Deep;\n",
            "run.adb": "with Deep;\nprocedure Run is\n   package Shortcut renames Deep;\n"
                       "   N : Integer;\nbegin\n   N := Shortcut.Work;\nend Run;\n",
        },
    },
}


def analyse(binary, root):
    """muundo's report for one tree."""
    done = subprocess.run(
        [binary, "analyze", "--root", root, "--output", "compact"],
        capture_output=True, text=True,
    )
    return json.loads(done.stdout)["data"]


def placed(binary, files, reaches):
    """Did muundo name the declaration this shape is about? And by which rule?"""
    work = tempfile.mkdtemp(prefix=f"muundo-shape-{os.getpid()}-")
    try:
        for name, text in files.items():
            with open(os.path.join(work, name), "w", encoding="utf-8") as handle:
                handle.write(text)
        report = analyse(binary, work)
        # CASE-INSENSITIVELY, because Ada is: `Deep` and `deep` are one name
        # there, and comparing them verbatim read every Ada cell as a miss.
        wanted = reaches.lower()
        for edge in report["call_edges"]:
            if edge.get("resolution") == "in_tree" and edge["callee"].lower().endswith(wanted):
                return edge.get("placed_by") or "placed"
        return None
    finally:
        shutil.rmtree(work, ignore_errors=True)


def main():
    """Print the shape-by-language matrix."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", default="./target/release/muundo")
    parser.add_argument("--shape", default=None, help="just this one")
    args = parser.parse_args()

    binary = os.path.abspath(args.bin)
    languages = sorted({
        lang for shape in SHAPES.values() for lang in shape if lang != "reaches"
    })
    wanted = {name: s for name, s in SHAPES.items() if args.shape in (None, name)}
    print(f"{'shape':20}" + "".join(f"{l[:9]:>11}" for l in languages))
    missing = []
    for name, shape in wanted.items():
        cells = [one_cell(binary, shape, lang) for lang in languages]
        print(f"{name:20}" + "".join(f"{c[:9]:>11}" for c in cells))
        missing += [(name, l) for l, cell in zip(languages, cells) if cell == "MISS"]
    for name, lang in missing:
        print(f"  missing: {lang:12} {name}")


def one_cell(binary, shape, language):
    """One cell: the rule that placed this shape here, `MISS`, or `-`."""
    files = shape.get(language)
    if files is None:
        return "-"
    written = {k: v for k, v in files.items() if k != "reaches"}
    reaches = files.get("reaches", shape["reaches"])
    return placed(binary, written, reaches) or "MISS"


if __name__ == "__main__":
    main()
