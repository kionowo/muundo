#!/usr/bin/env python3
"""What PHP actually called, recorded while it ran.

THIS RUNS THE PROGRAM, as `py_runtime_calls.py` does, with the same warning:
a test suite does what its author wrote, with this account's rights. It is a
measuring instrument for muundo's own development, pointed at corpora chosen
and read beforehand. Run it inside a sandbox with no egress — gVisor
level, the tree exposed and nothing else — never on a tree nobody has read.

PHP has no compiler that writes down what a call reaches. What it has is
Xdebug, whose function trace writes one line each time a function starts: the
function's name, whether PHP or the program declared it, and the file and
line of the call. `php_positions.php`, loaded before the program, writes at
its end where each function the program declared starts, so a name in the
trace becomes a position.

    scripts/php_runtime_calls.py <tree> <out.json> vendor/bin/phpunit

The command is a PHP script run with `php`, inside `<tree>`. The output is the
one `py_runtime_calls.py` writes, keyed `"file:line"`, files under `<tree>`
only, and `vendor/` counted outside the tree: it is what Composer installed.

# Which calls the source WRITES

| how the function started | filed under |
|---|---|
| a call on that line that writes the function's name — `f(`, `->m(`, `::m(`, `new C` for a constructor | `written` |
| the same, reaching a function of PHP, of an extension or of `vendor/` | `written`, as `["outside"]` |
| a function of PHP called it: `array_map($f, …)`, `usort`, an autoloader | `via` |
| no call names it: `(string) $x` running `__toString`, a property read running `__get`, `foreach` running `current`, a method nobody declares running `__call` | `implicit` |

A function `eval` wrote at run time — a mock Mockery or php-mock builds — has
no place in any source, and is set aside as `generated`.

A method that ran as the override of the one the source names — `$this->m()`
written in a parent class, run on a child — is also filed under `overrides`
with the methods it overrides, which the scorer accepts as the call
`py_runtime_calls.py` describes; a trait's abstract method counts among what
its implementation overrides. A constructor a class inherits is filed the
same way, with the class the line's `new` names among those that inherit it:
`new Standard()` runs the constructor of `Standard`'s parent, and the source
names `Standard`. The helper is loaded in every process the run starts, a
`@runInSeparateProcess` test's included, so each class is described. Where
the constructor that ran is PHP's own — `new Token()`, for a `Token` that
extends `PhpToken` — the call is the class the line names, when one class of
the tree of that name inherits it.
"""

import argparse
import collections
import glob
import json
import os
import re
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
# Where the run keeps its trace, inside the tree because a sandbox shows
# nothing else. A dot-directory, so muundo does not read the helper as the
# project's, and removed once read.
WORK = ".muundo-trace"
# The size of what a trace keeps of a parameter: nothing, which is what keeps
# a test suite's trace in the hundreds of megabytes instead of gigabytes.
QUIET = ["xdebug.var_display_max_depth=0", "xdebug.var_display_max_children=0",
         "xdebug.var_display_max_data=0", "xdebug.collect_return=0"]
# The functions PHP starts without the line naming them.
MAGIC = {
    "__tostring", "__get", "__set", "__isset", "__unset", "__destruct", "__invoke",
    "__call", "__callstatic", "__clone", "__serialize", "__unserialize", "__sleep",
    "__wakeup", "__set_state", "__debuginfo",
}
# What the trace names that is not a function: the script, an include, and
# `eval`, which PHP runs itself.
NOT_A_CALL = {"{main}", "include", "include_once", "require", "require_once", "eval"}
# The position of a function written at run time by `eval` — a mock.
GENERATED = ("<generated>",)
# `new Token(`, `new \\PhpParser\\Token(`
NEW = re.compile(r"\bnew\s+\\?([A-Za-z_][\w\\]*)")
# `App\{closure:/path/file.php:12-15}`
CLOSURE = re.compile(r"\{closure:(.+):(\d+)-\d+\}$")


def traced(tree, command):
    """Run `command` under Xdebug's trace in `tree`; the work directory."""
    work = os.path.join(tree, WORK)
    shutil.rmtree(work, ignore_errors=True)
    os.makedirs(work)
    helper = os.path.join(work, "positions.php")
    shutil.copy(os.path.join(HERE, "php_positions.php"), helper)
    settings = ["xdebug.mode=trace", "xdebug.start_with_request=yes", "xdebug.trace_format=1", "xdebug.use_compression=0",
                f"xdebug.output_dir={work}", "xdebug.trace_output_name=trace.%p.%r", *QUIET]
    args = ["php"] + [part for s in settings for part in ("-d", s)] + command
    env = dict(os.environ, MUUNDO_PHP_POSITIONS=os.path.join(work, "positions"),
               PHP_INI_SCAN_DIR=helper_in_every_process(work, helper))
    done = subprocess.run(args, cwd=tree, env=env)
    print(f"the run exited {done.returncode}", file=sys.stderr)
    return work


def helper_in_every_process(work, helper):
    """The `PHP_INI_SCAN_DIR` that loads the helper in EVERY process the run
    starts, its own scan directories kept (a blank entry is PHP's default).

    A `-d auto_prepend_file` reaches the first process only, and PHPUnit
    runs a `@runInSeparateProcess` test in a child it starts without it: a
    class only that child loaded was never described. ramsey-uuid's
    `testUsingDegradedFeatures` builds `new DegradedNumberConverter()` there,
    and with no `constructs` row saying the class inherits
    `BigNumberConverter::__construct`, the run could not say that the
    constructor it saw start is the class the line names. An ini file the
    child reads like the parent does carries the helper there too.
    """
    with open(os.path.join(work, "helper.ini"), "w", encoding="utf-8") as handle:
        handle.write(f"auto_prepend_file={helper}\n")
    return f"{os.environ.get('PHP_INI_SCAN_DIR', '')}:{work}"


def missing(work, known):
    """The classes and functions the traces call that `known` does not place:
    loaded only in a process PHPUnit started without the helper."""
    names = set()
    for trace in glob.glob(os.path.join(work, "trace.*.xt")):
        with open(trace, encoding="utf-8", errors="replace") as handle:
            for raw in handle:
                cols = raw.split("\t", 7)
                if len(cols) < 7 or cols[2] != "0" or cols[6] != "1":
                    continue
                name = cols[5]
                if name in NOT_A_CALL or name.startswith("{") or "{closure" in name:
                    continue
                if name.replace("->", "::").lower() not in known["positions"]:
                    names.add(re.split(r"->|::", name)[0])
    return sorted(names)


def resolved(tree, work, names):
    """Ask PHP, through the project's autoloader, where `names` are declared."""
    listing = os.path.join(work, "missing.json")
    with open(listing, "w", encoding="utf-8") as handle:
        json.dump(names, handle)
    env = dict(os.environ, MUUNDO_PHP_RESOLVE=listing,
               MUUNDO_PHP_POSITIONS=os.path.join(work, "positions"))
    subprocess.run(["php", "-d", "xdebug.mode=off", os.path.join(work, "positions.php")],
                   cwd=tree, env=env, check=False)


def declared(work):
    """Every process's positions, overrides and constructors, merged."""
    merged = {"positions": {}, "overrides": {}, "constructs": {}}
    for path in sorted(glob.glob(os.path.join(work, "positions.*.json"))):
        with open(path, encoding="utf-8") as handle:
            one = json.load(handle)
        for kind, table in merged.items():
            for key, value in (one.get(kind) or {}).items():
                if kind == "positions":
                    table.setdefault(key, value)
                else:
                    table.setdefault(key, [])
                    table[key].extend(v for v in value if v not in table[key])
    return merged


class Recorder:
    """What the traces say, filed as `py_runtime_calls.py` files it."""

    def __init__(self, root, known):
        """A recorder for the tree at `root`, placing names by `known`."""
        self.root = root.rstrip(os.sep) + os.sep
        self.known = known
        self.found = {kind: {} for kind in ("written", "via", "implicit")}
        self.overrides = {}
        self.aside = {"unpositioned": 0, "generated": 0}
        # The names a position was not found for, to say which they are.
        self.unpositioned = collections.Counter()
        self.lines = {}

    def relative(self, path):
        """`path` under the tree, or `None`: outside it, or what Composer installed."""
        if not path.startswith(self.root):
            return None
        rest = path[len(self.root):]
        if rest.startswith(("vendor/", WORK + "/")):
            return None
        return rest

    def line(self, path, number):
        """One source line, read once per file."""
        if path not in self.lines:
            try:
                with open(self.root + path, encoding="utf-8", errors="replace") as handle:
                    self.lines[path] = handle.read().split("\n")
            except OSError:
                self.lines[path] = []
        body = self.lines[path]
        return body[number - 1] if 0 < number <= len(body) else ""

    def target(self, name, user):
        """Where `name` starts: `("outside",)`, `(file, line)`, `GENERATED`,
        or `None`."""
        if not user:
            return ("outside",)
        closure = CLOSURE.search(name)
        if closure:
            where = (closure.group(1), int(closure.group(2)))
        else:
            where = self.known["positions"].get(name.replace("->", "::").lower())
            if where is None:
                return None
        if where[0] == GENERATED[0]:
            return GENERATED
        path = self.relative(where[0])
        return ("outside",) if path is None else (path, int(where[1]))

    def read(self, trace):
        """File every function start of one trace."""
        user_at = {}
        with open(trace, encoding="utf-8", errors="replace") as handle:
            for raw in handle:
                cols = raw.rstrip("\n").split("\t")
                if len(cols) < 10 or cols[2] != "0":
                    continue
                level, name, user = int(cols[0]), cols[5], cols[6] == "1"
                user_at[level] = user
                if name in NOT_A_CALL:
                    continue
                site_path = self.relative(cols[8])
                if site_path is None:
                    continue
                self.note(site_path, int(cols[9]), name, user, user_at.get(level - 1, True))

    def note(self, path, number, name, user, called_by_the_program):
        """File one function start, at the line that started it."""
        key = name.replace("->", "::").lower()
        where, magic = self.where_it_starts(self.line(path, number), name, key, user)
        if where is None:
            self.aside["unpositioned"] += 1
            self.unpositioned[name] += 1
            return
        if where == GENERATED:
            self.aside["generated"] += 1
            return
        kind = "written"
        if not called_by_the_program:
            kind = "via"
        elif magic or not self.writes(self.line(path, number), name):
            kind = "implicit"
        self.found[kind].setdefault((path, number), set()).add(where)
        if kind == "written" and where != ("outside",):
            self.note_overrides((path, number), key, where)

    def where_it_starts(self, text, name, key, user):
        """Where the function that started is, and whether `__call` stood in
        for it: `(position or None, bool)`."""
        where = self.target(name, user)
        if where == ("outside",) and key.endswith("::__construct"):
            return self.constructed(text, key) or where, False
        if where is None:
            magic = self.through_magic(name)
            return magic, magic is not None
        return where, False

    def note_overrides(self, site, key, where):
        """The methods the one that ran overrides, and the class the line's
        `new` names among those that inherit the constructor that ran, as
        other spellings of the call at `site`.

        ONLY THE CLASS THE LINE NAMES. Every class that inherits a constructor
        runs it, and listing them all made each of them a spelling of the
        call: ramsey-uuid's `throw new RandomSourceException(…)`
        (`RandomBytesGenerator.php:37`) runs `RuntimeException`'s, which
        eleven other exceptions of the tree inherit, and an answer naming
        `NameException` there would have been confirmed.
        """
        below = self.known["overrides"].get(key, []) + [
            c[:2] for c in self.inheriting_named(self.line(*site), key)]
        kept = [(p, int(n)) for p, n in ((self.relative(f), n) for f, n in below) if p is not None]
        if kept:
            self.overrides.setdefault(site, {})[where] = kept

    def through_magic(self, name):
        """Where the `__call` or `__callStatic` that ran for a method no class
        declares starts: the trace names the method the line wrote."""
        if "->" in name:
            owner, magic = name.split("->", 1)[0], "__call"
        elif "::" in name:
            owner, magic = name.split("::", 1)[0], "__callstatic"
        else:
            return None
        where = self.known["positions"].get(f"{owner}::{magic}".lower())
        if where is None or where[0] == GENERATED[0]:
            return None
        path = self.relative(where[0])
        return ("outside",) if path is None else (path, int(where[1]))

    def constructed(self, text, key):
        """The class of the tree a `new` on this line names, where the
        constructor that ran is PHP's: `new Token(…)` for a `Token` that
        extends `PhpToken` and declares none. One class of that name among
        those that inherit the constructor, or nothing."""
        found = {(c[0], int(c[1])) for c in self.inheriting_named(text, key)}
        if len(found) != 1:
            return None
        path, line = found.pop()
        path = self.relative(path)
        return None if path is None else (path, line)

    def inheriting_named(self, text, key):
        """The `constructs` rows of the constructor `key` whose class a `new`
        on this line names, by its short name."""
        written = {n.rsplit("\\", 1)[-1].lower() for n in NEW.findall(text)}
        return [c for c in self.known["constructs"].get(key, [])
                if len(c) > 2 and c[2].lower() in written]

    @staticmethod
    def writes(text, name):
        """Does this line write a call to `name`?"""
        short = re.split(r"->|::|\\", name)[-1].lower()
        if CLOSURE.search(name):
            return "(" in text
        lowered = text.lower()
        if short == "__construct":
            return re.search(r"\bnew\b", lowered) is not None or "__construct" in lowered
        if short in MAGIC and f"{short}(" not in lowered:
            return False
        return re.search(r"\b" + re.escape(short) + r"\s*\(", lowered) is not None

    def json(self):
        """The record, in `py_runtime_calls.py`'s shape."""
        return {
            **{kind: {f"{f}:{l}": sorted(map(list, t)) for (f, l), t in sites.items()}
               for kind, sites in self.found.items()},
            "overrides": {
                f"{f}:{l}": [[list(ran), sorted(map(list, below))] for ran, below in by_ran.items()]
                for (f, l), by_ran in self.overrides.items()
            },
            "set_aside": self.aside,
            "unpositioned": dict(self.unpositioned.most_common(20)),
        }


def main():
    """Run the command under the trace and write what it called."""
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("tree")
    parser.add_argument("out")
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    root = os.path.realpath(args.tree)
    work = traced(root, args.command)
    resolved(root, work, missing(work, declared(work)))
    recorder = Recorder(root, declared(work))
    for trace in sorted(glob.glob(os.path.join(work, "trace.*.xt"))):
        recorder.read(trace)
    shutil.rmtree(work, ignore_errors=True)
    with open(args.out, "w", encoding="utf-8") as handle:
        json.dump(recorder.json(), handle)
    sizes = ", ".join(f"{len(sites)} {kind}" for kind, sites in recorder.found.items())
    print(f"call sites recorded: {sizes}", file=sys.stderr)


if __name__ == "__main__":
    main()
