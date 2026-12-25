#!/usr/bin/env python3
"""Which trait a Rust symbol's function implements, read off the symbol alone.

rustc names every function it compiles, and the name of a method of a trait
impl SAYS which trait: `<similar::algorithms::capture::Capture as
similar::algorithms::hook::DiffHook>::finish`. That is the compiler's fact,
not muundo's, and it is what lets the Rust harness accept the trait's
declared method as the same call as the impl the IR reached — as the
Python and PHP harnesses accept the method an override overrides.

Both manglings are read: v0 (`_R…`, RFC 2603, what this toolchain emits) by
the parser below, and legacy (`_ZN…`) through `c++filt`'s demangled text.
Only the PATH is decoded; a type or a constant is skipped over, never
rendered. Anything the parser does not know reads as `None`: no symbol is
ever guessed into a trait.

    python3 scripts/rust_symbols.py SYMBOL...
"""
import re
import subprocess
import sys

BASIC = set("abcdefhijlmnopstuvxyz")
BASE62 = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ"


class NotV0(ValueError):
    """The text is not a v0 symbol this parser reads."""


class V0:
    """A cursor over one v0 symbol, past its `_R`.

    Paths come back as tuples: `("crate", name)`, `("nested", namespace,
    parent, name)`, `("impl", self_type)`, `("trait_impl", self_type, trait)`
    and `("trait_def", self_type, trait)`. A type is a path, or `("type",)`.
    """

    def __init__(self, text):
        """Start at the first character after `_R` and its version."""
        self.text, self.pos = text, 0
        while self.pos < len(text) and text[self.pos].isdigit():
            self.pos += 1

    def peek(self):
        """The next character, `""` at the end."""
        return self.text[self.pos] if self.pos < len(self.text) else ""

    def take(self):
        """The next character, consumed."""
        c = self.peek()
        if not c:
            raise NotV0("ran out")
        self.pos += 1
        return c

    def base62(self):
        """A `base-62-number`: `_` is 0, `<digits>_` is their value plus one."""
        if self.peek() == "_":
            self.pos += 1
            return 0
        value = 0
        while self.peek() != "_":
            value = value * 62 + BASE62.index(self.take())
        self.pos += 1
        return value + 1

    def disambiguator(self):
        """An optional `s<base-62>`, dropped."""
        if self.peek() == "s":
            self.pos += 1
            self.base62()

    def identifier(self):
        """`[disambiguator] ["u"] <length> ["_"] <bytes>`."""
        self.disambiguator()
        return self.undisambiguated()

    def undisambiguated(self):
        """`["u"] <length> ["_"] <bytes>`, the bytes as text."""
        if self.peek() == "u":
            self.pos += 1
        start = self.pos
        # `decimal-number` is `0` or a number without a leading zero: a
        # closure's empty name is `0`, and `s_00` is two of them in a row.
        if self.peek() == "0":
            self.pos += 1
        else:
            while self.peek().isdigit():
                self.pos += 1
        if start == self.pos:
            raise NotV0("an identifier without a length")
        length = int(self.text[start:self.pos])
        if self.peek() == "_":
            self.pos += 1
        name = self.text[self.pos:self.pos + length]
        self.pos += length
        return name

    def backref(self, read):
        """`B<base-62>`: what `read` reads at that offset of the symbol."""
        target = self.base62()
        saved, self.pos = self.pos, target
        try:
            return read()
        finally:
            self.pos = saved

    def path(self):
        """One `path`."""
        tag = self.take()
        if tag == "C":
            return ("crate", self.identifier())
        if tag == "N":
            namespace = self.take()
            parent = self.path()
            return ("nested", namespace, parent, self.identifier())
        if tag in "MX":
            # `impl-path`: where the impl is written, then the type it is for.
            self.disambiguator()
            self.path()
            self_type = self.path_or_type()
            return ("impl", self_type) if tag == "M" else ("trait_impl", self_type, self.path())
        if tag == "Y":
            self_type = self.path_or_type()
            return ("trait_def", self_type, self.path())
        if tag == "I":
            inner = self.path()
            self.generic_arguments()
            return inner
        if tag == "B":
            return self.backref(self.path)
        raise NotV0(f"no path starts with {tag!r}")

    def generic_arguments(self):
        """`{generic-arg} E`, skipped."""
        while self.peek() != "E":
            if self.peek() == "L":
                self.pos += 1
                self.base62()
            elif self.peek() == "K":
                self.pos += 1
                self.const()
            else:
                self.path_or_type()
        self.pos += 1

    def path_or_type(self):
        """A `type`: a path where it is one, `("type",)` otherwise."""
        c = self.peek()
        if c in BASIC:
            self.pos += 1
            return ("type",)
        if c in "CNMXYI" or c == "B":
            return self.path() if c != "B" else self.backref_type()
        return self.composite_type(self.take())

    def backref_type(self):
        """A back-reference where a type stands."""
        self.pos += 1
        return self.backref(self.path_or_type)

    def composite_type(self, tag):
        """An array, slice, reference, pointer, tuple, function or `dyn`."""
        if tag in "SPO":
            self.path_or_type()
        elif tag == "A":
            self.path_or_type()
            self.const()
        elif tag in "RQ":
            self.lifetime()
            self.path_or_type()
        elif tag == "T":
            self.types_until_end()
        elif tag == "F":
            self.function_signature()
        elif tag == "D":
            self.dyn_bounds()
            self.lifetime()
        else:
            raise NotV0(f"no type starts with {tag!r}")
        return ("type",)

    def lifetime(self):
        """An optional `L<base-62>`."""
        if self.peek() == "L":
            self.pos += 1
            self.base62()

    def types_until_end(self):
        """`{type} E`."""
        while self.peek() != "E":
            self.path_or_type()
        self.pos += 1

    def function_signature(self):
        """`[binder] ["U"] ["K" abi] {type} E type`."""
        if self.peek() == "G":
            self.pos += 1
            self.base62()
        if self.peek() == "U":
            self.pos += 1
        if self.peek() == "K":
            self.pos += 1
            if self.peek() == "C":
                self.pos += 1
            else:
                self.undisambiguated()
        self.types_until_end()
        self.path_or_type()

    def dyn_bounds(self):
        """`[binder] {path {"p" name type}} E`."""
        if self.peek() == "G":
            self.pos += 1
            self.base62()
        while self.peek() != "E":
            self.path()
            while self.peek() == "p":
                self.pos += 1
                self.undisambiguated()
                self.path_or_type()
        self.pos += 1

    def const(self):
        """A constant: `p`, a back-reference, or a type and its hex digits."""
        if self.peek() == "p":
            self.pos += 1
            return
        if self.peek() == "B":
            self.backref_type()
            return
        self.path_or_type()
        if self.peek() == "n":
            self.pos += 1
        while self.peek() != "_":
            if self.take() not in "0123456789abcdef":
                raise NotV0("a constant this parser does not read")
        self.pos += 1


def segments(path):
    """A path as its names, `["similar", "algorithms", "hook", "DiffHook"]`;
    `None` for one that goes through an impl."""
    if path[0] == "crate":
        return [path[1]]
    if path[0] == "nested":
        parent = segments(path[2])
        return None if parent is None else parent + [path[3]]
    if path[0] == "trait_def":
        return segments(path[2])
    return None


def from_v0(symbol):
    """`(trait segments, method)` for a v0 symbol of a trait impl's method."""
    try:
        path = V0(symbol[2:]).path()
    except (NotV0, ValueError, IndexError):
        return None
    if path[0] != "nested" or path[1] != "v" or path[2][0] != "trait_impl":
        return None
    trait = segments(path[2][2])
    return None if trait is None else (trait, path[3])


# `<similar::x::Foo as similar::DiffHook>::finish::h0123456789abcdef`
LEGACY = re.compile(r"^<.+ as ([\w:]+)(?:<.*>)?>::(\w+)(?:::h[0-9a-f]{16})?$")


def from_legacy(demangled):
    """`(trait segments, method)` out of c++filt's text of a legacy symbol."""
    found = LEGACY.match(demangled)
    return None if found is None else (found.group(1).split("::"), found.group(2))


def trait_methods(symbols):
    """`{symbol: (trait segments, method)}` for every symbol of `symbols` that
    names a method of a trait impl; the others are left out."""
    found = {s: from_v0(s) for s in symbols if s.startswith("_R")}
    legacy = sorted(s for s in symbols if s.startswith("_ZN"))
    if legacy:
        done = subprocess.run(["c++filt"], input="\n".join(legacy), capture_output=True, text=True)
        found.update(zip(legacy, map(from_legacy, done.stdout.split("\n"))))
    return {s: t for s, t in found.items() if t is not None}


if __name__ == "__main__":
    for symbol, (trait, method) in trait_methods(sys.argv[1:]).items():
        print(f"{symbol}\t{'::'.join(trait)}::{method}")
