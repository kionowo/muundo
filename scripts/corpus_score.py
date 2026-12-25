#!/usr/bin/env python3
"""Protocol v3: internal recall and precision over answers, with explicit scope.

Usage: corpus_score.py LANGUAGE CORPUS BINARY [SERVER|-] [--only RULE]
Optional --audit FILE saves the comparison and its provenance.
Legacy percentages are not comparable to protocol v3; v2's precision is kept
as `precision_matched`.
"""
import argparse
import hashlib
import json
import os
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import corpus_rust as ir
import corpus_protocol as protocol

CORPUS = os.path.expanduser(os.environ.get("MUUNDO_CORPUS_ROOT", "~/corpus"))
HERE = Path(__file__).resolve().parent
OWN_TALLY = {
    "arkts": "corpus_arkts.py", "go": "corpus_go.py", "ada": "corpus_ada.py",
    "c": "corpus_c.py", "python": "corpus_calls.py",
}


def oracle_of(which, root, lsp=None, metadata=None):
    """Return expectations and site-key shape; keep the build's limitations.

    Split in two only to stay under the complexity ceiling: the halves are the
    oracles that COMPILE the tree and the ones that read it with a checker.
    """
    meta = metadata if metadata is not None else {}
    found = a_compiled_oracle(which, root, meta)
    if found is not None:
        return found
    return a_checked_oracle(which, root, meta)


def a_compiled_oracle(which, root, meta):
    """The oracles that build the tree: C++ and Rust. `None` for the others."""
    if which == "cpp":
        import corpus_cpp as h
        defines = os.environ.get("MUUNDO_CPP_DEFINES", "").split()
        includes = [os.path.join(root, "include"), root]
        cmake_args = os.environ.get("MUUNDO_CPP_CMAKE", "").split()
        vendored = os.environ.get("MUUNDO_CPP_VENDORED", "").split()
        # What clang compiled at each site, the calls no line writes included:
        # popped by `by_position` for precision, never published.
        observed = meta["_observed"] = {}
        # What the IR proves it cannot name, for `blind_for`: never published.
        compiled = meta["_compiled"] = {}
        oracle, built, skipped = h.oracle_of(root, includes, "c++17", defines, cmake_args,
                                             vendored, meta, observed, compiled)
        meta.update(units_built=built, units_skipped=skipped,
                    target_domain="compiled_target", includes=includes,
                    defines=defines, standard="c++17")
        return oracle, False
    if which == "rust":
        package = os.environ.get("MUUNDO_RUST_PACKAGE")
        if package is None and os.path.basename(root) == "clap":
            package = "clap_builder"
        meta.update(target_domain="compiled_target", package=package,
                    oracle_scope="one_library_ir_module")
        # The symbol each target was reached through, for `as_declared_for`:
        # never published.
        callees = meta["_callees"] = {}
        with open(ir.emit_ir(root, os.path.join(root, "target-ir"), package),
                  encoding="utf-8", errors="replace") as fh:
            return ir.oracle_edges(fh.read(), root, callees=callees), False
    return None


def a_checked_oracle(which, root, meta):
    """The oracles that read the tree with a checker or its bytecode."""
    if which == "java":
        import corpus_java as h
        meta["target_domain"] = "source_declaration"
        return h.oracle_edges(root, os.environ.get("MUUNDO_JAVA_CLASSPATH"),
                              os.path.join(root, ".mj.jsonl")), True
    if which == "csharp":
        import corpus_csharp as h
        meta["target_domain"] = "declared_symbol"
        return h.oracle_edges(root, h.DEFAULT_CHECKER), True
    if which in {"ts", "js", "tsx"}:
        import corpus_ts as h
        # A checker may name a property signature or a parameter, not executable code.
        meta["target_domain"] = "declared_symbol"
        return h.oracle_edges(root, str(HERE / "ts_callgraph.js")), True
    if which == "kotlin":
        import corpus_kotlin as h
        classes = os.environ.get("MUUNDO_KOTLIN_CLASSES") or os.path.join(
            CORPUS, os.pardir, f"{os.path.basename(root)}-classes")
        meta.update(target_domain="source_named_bytecode_target",
                    classes=os.path.realpath(classes), class_freshness="unverified")
        return h.oracle_edges(root, classes, "javap", diagnostics=meta), True
    if which == "go":
        import corpus_go as h
        meta["target_domain"] = "resolution_class"
        return h.oracle_edges(root, h.module_path(root)), False
    raise ValueError(f"no oracle for {which}")


def own_tally(which, root, binary, lsp, extra):
    """Consume the adapter's v2 measurement, not unrelated legacy buckets."""
    if which == "c" and extra:
        raise ValueError("the C pair oracle does not support --only")
    if which == "python" and (lsp or extra):
        raise ValueError("the PyCG pair oracle does not support LSP or --only")
    args = [sys.executable, str(HERE / OWN_TALLY[which]), root, "--bin", binary]
    if lsp:
        args += ["--lsp", lsp]
    done = subprocess.run(args + extra, capture_output=True, text=True, check=True)
    raw = json.loads(done.stdout)
    return raw["measurement"], raw


def blind_for(which, report, metadata):
    """`blind(site, spellings)` for the oracles that cannot see some answers
    by construction, `None` for the others: a Rust aggregate, and in C++ a
    construction that compiles to no call or a call through a register.
    Pops what the oracle left in `metadata` for it, which is never published."""
    compiled = metadata.pop("_compiled", None)
    if which == "rust":
        return ir.blind_to_aggregates(report)
    if which == "cpp" and compiled is not None:
        import corpus_cpp
        return corpus_cpp.blind_to(report, compiled)
    return None


def as_declared_for(which, root, oracle, said, report, metadata):
    """The oracle with each expectation spelled as muundo spelled the same
    call, and `also`, the other spellings precision accepts at a site.

    C++: what clang compiled there, the calls no line writes included. Rust:
    a call the IR reached in a trait impl is also the trait's declared method
    (`corpus_rust.trait_overrides`), the relation the run oracles read off
    PHP's reflection and Python's MRO. Pops what the oracle left in
    `metadata` for it.
    """
    also = metadata.pop("_observed", None)
    callees = metadata.pop("_callees", None)
    if which != "rust" or callees is None:
        return oracle, also
    import corpus_python as by_its_run
    overrides = ir.trait_overrides(callees, report, set(ir.workspace_crates(root)))
    oracle = by_its_run.as_declared(oracle, overrides, said, lambda t: t)
    also = {}
    for site_key, by_ran in overrides.items():
        path, line = site_key.rsplit(":", 1)
        also.setdefault((path, int(line)), set()).update(
            ("in_tree", b[0], int(b[1])) for _, below in by_ran for b in below)
    return oracle, also


def by_position(which, root, binary, lsp=None, only=None):
    """Measure a language whose oracle names a POSITION, and record its scope.

    The digests are the point of the audit: a score is only reproducible beside
    the expectations it was computed from and the sources they were read out of.
    """
    metadata = {}
    oracle, by_name = oracle_of(which, root, lsp, metadata)
    report = ir.muundo_report(os.path.abspath(binary), root, lsp)
    aliases = {}
    said, declarations = ir.muundo_answer(
        os.path.abspath(binary), root, lsp, by_name=by_name, only=only, report=report,
        parameters_are_declarations=which in {"ts", "js", "tsx"}, aliases=aliases)
    # NO `named_at`: `compare` no longer excludes what the source did not write.
    # See the note on [`corpus_rust.what_the_source_wrote`] — the exclusion was
    # right about the phenomenon and wrong about where it read it from.
    oracle, also = as_declared_for(which, root, oracle, said, report, metadata)
    found = ir.compare(oracle, said, ir.read_sources(root, oracle), declarations,
                       aliases=aliases, also=also, blind=blind_for(which, report, metadata))
    measurement = protocol.summarize(
        found, unit="file_line_name_target_set" if by_name else "file_line_target_set",
        target_domain=metadata.get("target_domain", "declaration_position"))
    measurement["oracle_sites"] = len(oracle)
    if "units_built" in metadata:
        measurement = protocol.build_scope(
            measurement, metadata["units_built"], metadata["units_skipped"])
    measurement["oracle_metadata"] = metadata
    measurement["analysis_partial"] = report.get("partial_analysis", [])
    measurement["analyzer_provenance"] = report.get("analyzer_provenance", {})
    digest = lambda obj: hashlib.sha256(
        json.dumps(obj, sort_keys=True, ensure_ascii=True).encode()).hexdigest()
    expectations = [[site, sorted(targets)] for site, targets in sorted(oracle.items())]
    measurement["oracle_sha256"] = digest(expectations)
    measurement["source_hashes_sha256"] = digest(report.get("file_hashes", {}))
    return measurement, {"expectations": expectations, "comparison": found,
                         "source_hashes": report.get("file_hashes", {})}


def where(row_of_the_comparison):
    """Only for the single-expectation agreed/error rows."""
    values = protocol.targets(row_of_the_comparison[1])
    if len(values) != 1:
        raise ValueError("a multi-target row must be flattened before counting")
    return values[0][0]


def main():
    """Print one row of the table as JSON, with the binary that produced it.

    `--audit` writes the expectations and the comparison beside the row, so a
    figure can be re-derived rather than believed.
    """
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("language", choices=sorted(set(OWN_TALLY) |
                        {"java", "csharp", "cpp", "ts", "js", "tsx", "rust", "kotlin"}))
    parser.add_argument("corpus")
    parser.add_argument("binary")
    parser.add_argument("server", nargs="?", default=None)
    parser.add_argument("--only")
    parser.add_argument("--audit", help="write expectations/buckets and provenance as JSON")
    args = parser.parse_args()
    root = os.path.realpath(args.corpus)
    binary = os.path.abspath(args.binary)
    lsp = None if args.server in {None, "-"} else args.server
    extra = ["--only", args.only] if args.only else []
    if args.language in OWN_TALLY:
        measured, audit = own_tally(args.language, root, binary, lsp, extra)
    else:
        measured, audit = by_position(args.language, root, binary, lsp,
                                      {args.only} if args.only else None)
    measured.update(language=args.language, corpus=os.path.basename(root),
                    lsp=lsp or "none", rule=args.only or "all",
                    binary_sha256=hashlib.sha256(Path(binary).read_bytes()).hexdigest())
    if args.audit:
        Path(args.audit).write_text(json.dumps(
            {"measurement": measured, "audit": audit}, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(measured))


if __name__ == "__main__":
    main()
