#!/usr/bin/env python3
"""What Python actually called, recorded while it ran.

THIS RUNS THE PROGRAM. That is the whole method and the whole risk: a test
suite does what its author wrote — it opens files, listens on sockets, and on
a hostile tree it does whatever that tree wants, with this account's rights.

It is a MEASURING instrument for muundo's own development, pointed at corpora
chosen and read beforehand, inside a container. It is not part of what muundo
does to a customer's code: `muundo analyze` never executes anything, and that
is the property the whole engine is built on. Nothing here is wired into it.

Before pointing this at a tree nobody has read, put it somewhere a hostile
program cannot reach anything — a container with no network and no mounted
secrets. The rest of this workspace exists for that; this script does none of
it for you.

It has been run that way, inside a sandbox (gVisor, no egress,
the tree mounted read-only), on click's `test_basic` and `test_options`:

    773 tests, 1 397 call sites in 6.7 s, against 1 388 in 5.8 s outside

The same answer to within nine sites, for 1.17x the wall clock. It was 12x
until the filename test below was memoised: asked on every function call, it
touched the filesystem each time, and a sandbox that intercepts syscalls
charges for each one. gVisor itself costs nothing measurable on computation
and about 1.6x on a syscall-heavy test suite.

Two things have to be arranged: the test runner goes INSIDE the exposed tree,
because nothing outside it is visible — which is why a dot-directory is
excluded below, or pytest's own frames read as the project's — and the result
comes back on stdout, because the sandbox's filesystem is not the host's.


Every other oracle here is a compiler. Python has none — and it has something
no compiled language offers: the program itself, which can be asked what it
called. `sys.monitoring` reports every `CALL` instruction with the object it
calls, and every function that starts with its frame, so the call SITE's line
and the callee's `def` line both come out of one run.

    scripts/py_runtime_calls.py <tree> <out.json> <command…>

The command is run with the recorder installed; `pytest` is the usual one. The
output keys every site exactly as the compiled-language harnesses key theirs,
`"file:line"`, and holds only files under `<tree>`, on both ends.

# Which calls the source WRITES

A function can start without any line writing a call to it, and those are
filed apart, because no reader of the source could point at them:

| how the function started | filed under |
|---|---|
| the line's `CALL` called it — a function, a bound method, a class whose `__init__`, `__new__` or `__call__` it is | `written` |
| the line's `CALL` called something the tree does not declare — a built-in, the standard library, a dependency | `written`, as `["outside"]` |
| something the line called, called it: `sorted(xs, key=f)`, `str(x)` running `__str__`, a class statement running its body | `via` |
| no call at all: a property read, an operator, a `with`, a `for` resuming a generator | `implicit` |

A class is recorded at its own `class` line, because that is what the source
names: `IntRange(0, 5)` reaches the `__init__` a base class declares, and the
answer the source supports is `IntRange`. A generator function starts at its
first `next()`, not where it is called, so it is recorded when the `CALL`
reaches it.

# What it sees that no reader of the source can

A call through a dict of functions, a method found by the MRO, a decorator's
wrapper: the running program resolves all of them, and writes down what it
resolved. That is the point — it measures what muundo would have to infer.

# What it does NOT see

A branch the run never took. This is a lower bound on the call graph, never an
upper one, so a call it does not record is not evidence against anything: the
comparison counts only the sites it DID record.
"""

import ast
import builtins
import functools
import json
import os
import runpy
import sys

FOUND = {kind: {} for kind in ("written", "via", "implicit")}
# For a method that ran at a site, the methods of the same name it overrides:
# `{site: {ran: {overridden, …}}}`.
OVERRIDES: dict = {}
ROOT = ""
TOOL = sys.monitoring.PROFILER_ID
EVENTS = sys.monitoring.events

# The flags of a code object that starts at its first `next()`, not at its call.
DEFERRED = 0x20 | 0x80 | 0x200  # CO_GENERATOR | CO_COROUTINE | CO_ASYNC_GENERATOR

# The last `CALL` each frame executed: `(code, offset, line, callable)`. Keyed
# by the frame's id and checked against its code, since an id outlives nothing.
LAST_CALL: dict[int, tuple] = {}


# Every filename the run has judged, and what it decided. ONE ENTRY PER FILE,
# not per call: this is asked on every function call a program makes, and it
# used to touch the filesystem each time. Under a sandbox that intercepts
# syscalls, that turned a 15-second run into 175 seconds — the tracer's cost,
# not the sandbox's.
JUDGED: dict[str, str | None] = {}


def relative(path):
    """This file's path inside the tree, or `None` if it is not in it."""
    if path not in JUDGED:
        JUDGED[path] = decide(path)
    return JUDGED[path]


def decide(path):
    """The same question, answered once per filename."""
    if not path or path.startswith("<") or not os.path.isabs(path):
        return None
    whole = os.path.abspath(path)
    # A FILE THAT EXISTS, because the interpreter names its frozen standard
    # library `<frozen os>` and a relative name resolves under the working
    # directory — so `os.path.join` was recorded as a call inside click.
    if not whole.startswith(ROOT) or not os.path.isfile(whole):
        return None
    inside = whole[len(ROOT):]
    # NOT A DOT-DIRECTORY. Running this in a sandbox means putting the test
    # runner itself inside the tree, because nothing outside it is visible —
    # and pytest's own frames then read as the project's, which counted 3 500
    # call sites where the same run outside counted 1 388.
    if any(part.startswith(".") for part in inside.split(os.sep)):
        return None
    return inside


@functools.cache
def line_of(code, offset):
    """The line an instruction of `code` was written on."""
    for start, end, line in code.co_lines():
        if start <= offset < end:
            return line
    return code.co_firstlineno


def started_by(callable_, code):
    """Is `code` what calling `callable_` runs first — and if so, the position
    the source names for it?"""
    target = callable_
    while isinstance(target, functools.partial):
        target = target.func
    func = getattr(target, "__func__", target)
    if getattr(func, "__code__", None) is code:
        return code.co_filename, code.co_firstlineno
    if isinstance(target, type):
        if code.co_name in ("__init__", "__new__", "__call__") and runs(target, code):
            return class_position(target)
        return None
    call = getattr(type(target), "__call__", None)
    if getattr(call, "__code__", None) is code:
        return code.co_filename, code.co_firstlineno
    return None


def runs(cls, code):
    """Does `code` belong to a method the class or its metaclass finds?"""
    for owner in (*cls.__mro__, *type(cls).__mro__):
        for name in ("__init__", "__new__", "__call__"):
            found = owner.__dict__.get(name)
            found = getattr(found, "__func__", found)
            if getattr(found, "__code__", None) is code:
                return True
    return False


@functools.cache
def class_position(cls):
    """The file and `class` line a class was declared on, read off its source."""
    module = sys.modules.get(cls.__module__)
    path = getattr(module, "__file__", None)
    tree = parsed(path) if path and relative(path) is not None else None
    if tree is None:
        return None
    for node in ast.walk(tree):
        if isinstance(node, ast.ClassDef) and node.name == cls.__name__:
            first = min([node.lineno, *(d.lineno for d in node.decorator_list)])
            if qualified(tree, node) == cls.__qualname__:
                return path, first
    return None


@functools.cache
def parsed(path):
    """A module of the tree, parsed once."""
    try:
        with open(path, encoding="utf-8") as handle:
            return ast.parse(handle.read())
    except (OSError, SyntaxError, ValueError):
        return None


def qualified(tree, wanted):
    """The `__qualname__` a class statement gives its class."""
    def walk(node, prefix):
        """Every class under `node`, with its dotted path."""
        for child in ast.iter_child_nodes(node):
            if isinstance(child, ast.ClassDef):
                name = f"{prefix}{child.name}"
                if child is wanted:
                    return name
                found = walk(child, f"{name}.")
            elif isinstance(child, (ast.FunctionDef, ast.AsyncFunctionDef)):
                found = walk(child, f"{prefix}{child.name}.<locals>.")
            else:
                found = walk(child, prefix)
            if found:
                return found
        return None

    return walk(tree, "")


def note(kind, site, target):
    """One call, filed under how the source shows it."""
    there = relative(target[0]) if target else None
    if there is not None:
        FOUND[kind].setdefault(site, set()).add((there, target[1]))


def on_call(code, offset, callable_, arg0):
    """A `CALL` in the tree: file what it reaches outside, and remember what it
    called so the function it starts can be filed when it does."""
    here = relative(code.co_filename)
    if here is None:
        return sys.monitoring.DISABLE
    if not written(callable_):
        return None
    frame = sys._getframe(1)
    line = line_of(code, offset)
    LAST_CALL[id(frame)] = (code, offset, line, callable_)
    overridden(here, line, callable_, arg0)
    reached = reaches(callable_)
    if reached == "outside":
        FOUND["written"].setdefault((here, line), set()).add(("outside",))
    elif reached is not None:
        note("written", (here, line), reached)
    return None


def overridden(here, line, callable_, arg0):
    """Note the methods of the tree a bound method overrides.

    `self.convert(…)` written in `ParamType` runs `BoolParamType.convert` when
    `self` is one: the run names the override, and the source — like the
    compiler every other harness asks — names the method the class it is
    written in declares. Both are the call; the scorer accepts either.

    `self.convert(…)` reaches the `CALL` as the plain function with `self` as
    its first argument, which is why `arg0` stands in for `__self__`.
    """
    func = getattr(callable_, "__func__", None)
    owner = getattr(callable_, "__self__", None)
    if func is None and arg0 is not sys.monitoring.MISSING:
        func, owner = callable_, arg0
    name = getattr(func, "__name__", None)
    code = getattr(func, "__code__", None)
    if code is None or owner is None or name is None or relative(code.co_filename) is None:
        return
    mro = owner.__mro__ if isinstance(owner, type) else type(owner).__mro__
    found = set(beneath(mro, name, func))
    if found:
        ran = (relative(code.co_filename), code.co_firstlineno)
        OVERRIDES.setdefault((here, line), {}).setdefault(ran, set()).update(found)


def beneath(mro, name, func):
    """The tree's methods named `name` that `func` overrides: those the MRO
    holds after the class declaring `func`."""
    below = False
    for cls in mro:
        held = cls.__dict__.get(name)
        held = getattr(held, "__func__", held)
        if held is func:
            below = True
            continue
        other = getattr(held, "__code__", None)
        if below and other is not None and relative(other.co_filename) is not None:
            yield relative(other.co_filename), other.co_firstlineno


def written(callable_):
    """Does a `CALL` of this object stand for a call the source writes?

    A generator expression is built and called on the line that writes it,
    a `with` calls `__exit__` with a `CALL` of its own, and a `class`
    statement calls `__build_class__`: none of them is a call anybody wrote.
    """
    if callable_ is builtins.__build_class__:
        return False
    code = getattr(getattr(callable_, "__func__", callable_), "__code__", None)
    if code is not None and code.co_name in ("<genexpr>", "<listcomp>", "<setcomp>", "<dictcomp>"):
        return False
    return getattr(callable_, "__name__", None) not in ("__exit__", "__aexit__")


def reaches(callable_):
    """What a `CALL` of this object reaches, when the `CALL` alone says it:
    `"outside"`, the position of a class or a generator function of the tree,
    or `None` when the function it starts will say."""
    target = callable_
    while isinstance(target, functools.partial):
        target = target.func
    target = unwrapped(target)
    if isinstance(target, type):
        position = class_position(target)
        if position is None or relative(position[0]) is None:
            return "outside"
        return position
    func = getattr(target, "__func__", target)
    code = getattr(func, "__code__", None)
    if code is None:
        call = getattr(type(target), "__call__", None)
        code = getattr(call, "__code__", None)
        if code is None:
            return "outside"
    if relative(code.co_filename) is None:
        return "outside"
    if code.co_flags & DEFERRED:
        return code.co_filename, code.co_firstlineno
    return None


def unwrapped(target):
    """The function a `functools.wraps` wrapper stands for, when the wrapper
    itself is not the tree's: `functools.cache` over a function of the tree
    runs that function."""
    seen = 0
    while seen < 8 and hasattr(target, "__wrapped__"):
        code = getattr(getattr(target, "__func__", target), "__code__", None)
        if code is not None and relative(code.co_filename) is not None:
            break
        try:
            target = target.__wrapped__
        except Exception:  # noqa: BLE001 — a proxy may raise anything here
            break
        seen += 1
    return target


def on_start(code, _offset):
    """A function of the tree starting: file it by what started it."""
    if relative(code.co_filename) is None:
        return sys.monitoring.DISABLE
    if code.co_flags & DEFERRED:
        return None
    frame = sys._getframe(1)
    back = frame.f_back
    if back is None:
        return None
    here = relative(back.f_code.co_filename)
    if here is None:
        return None
    last = LAST_CALL.get(id(back))
    if last is not None and last[0] is not back.f_code:
        last = None
    own = (code.co_filename, code.co_firstlineno)
    if last is None:
        note("implicit", (here, back.f_lineno), own)
        return None
    _, offset, line, callable_ = last
    named = started_by(callable_, code)
    if named is not None:
        note("written", (here, line), named)
    elif back.f_lasti == offset:
        note("via", (here, line), own)
    else:
        note("implicit", (here, back.f_lineno), own)
    return None


def main():
    """Run the command under the recorder and write what it called."""
    global ROOT
    ROOT = os.path.abspath(sys.argv[1]) + os.sep
    out = sys.argv[2]
    sys.argv = sys.argv[3:]
    sys.path.insert(0, os.path.join(ROOT, "src"))
    sys.path.insert(0, ROOT)
    sys.monitoring.use_tool_id(TOOL, "py_runtime_calls")
    sys.monitoring.register_callback(TOOL, EVENTS.CALL, on_call)
    sys.monitoring.register_callback(TOOL, EVENTS.PY_START, on_start)
    sys.monitoring.set_events(TOOL, EVENTS.CALL | EVENTS.PY_START)
    try:
        runpy.run_module(sys.argv[0], run_name="__main__", alter_sys=True)
    except SystemExit:
        pass
    finally:
        sys.monitoring.set_events(TOOL, 0)
        sys.monitoring.free_tool_id(TOOL)
    with open(out, "w", encoding="utf-8") as handle:
        json.dump(
            {
                **{
                    kind: {f"{f}:{l}": sorted(map(list, t)) for (f, l), t in sites.items()}
                    for kind, sites in FOUND.items()
                },
                "overrides": {
                    f"{f}:{l}": [[list(ran), sorted(map(list, below))] for ran, below in by_ran.items()]
                    for (f, l), by_ran in OVERRIDES.items()
                },
            },
            handle,
        )
    sizes = ", ".join(f"{len(sites)} {kind}" for kind, sites in FOUND.items())
    print(f"call sites recorded: {sizes}", file=sys.stderr)


if __name__ == "__main__":
    main()
