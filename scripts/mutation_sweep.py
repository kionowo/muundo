#!/usr/bin/env python3
"""Run the mutation sweep in resumable chunks.

`cargo mutants` has no resume: interrupt it and the whole run is lost. A full
sweep of this workspace is several days of machine time, so it has to survive
being switched off.

WHAT MAKES A RESUME HONEST. A mutation result belongs to one exact tree. Edit a
line and the mutants below it move, so a result recorded against the old tree
names something that no longer exists. This script therefore fingerprints the
content of every file git tracks (see `fingerprint`): if nothing tracked
changed, every recorded result still names the same mutant, and the sweep
resumes. If something did, the script says which state it is refusing and why,
and keeps the old results under their own fingerprint rather than mixing them.

HOW IT RESUMES. `--shard k/n` is a stable, contiguous slice of that list, so the
work splits into fixed chunks. A finished chunk is recorded; an interrupted one
is not, and re-runs whole next time. Nothing else is assumed about how
cargo-mutants numbers its shards, so nothing here can drift from what the tool
actually does. The most that a power cut costs is one chunk.

The state lives on the durable volume at ~/.config, NOT under /tmp or /var/tmp:
those sit on the container's overlay and vanish when it is rebuilt.

    scripts/mutation_sweep.py status
    scripts/mutation_sweep.py run --minutes 120 --cores 4,5 --jobs 2
    scripts/mutation_sweep.py survivors

There is deliberately no way to fold in the output of a run made outside this
script. Matching a recorded mutant by name proves the mutation sits at the same
line, not that the code around it is unchanged — and a chunk re-runs whole
anyway, so an import buys no time and can only make a count wrong.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import signal
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
STATE_DIR = Path(
    os.environ.get("MUUNDO_SWEEP_STATE", Path.home() / ".config" / "muundo" / "mutation-sweep")
)
SCRATCH = Path("/var/tmp/mutants-scratch")

# Selection passed to every cargo-mutants call. It is part of the fingerprint:
# change it and the list changes, which is exactly the invalidation we want.
SELECT = ["--exclude", "python/src/lib.rs"]

OUTCOMES = ("caught", "missed", "unviable", "timeout")


# ── the tree's identity ──────────────────────────────────────────────────────


def cargo_env() -> dict[str, str]:
    """The environment every cargo call runs in."""
    # A stale VIRTUAL_ENV points at a host path that does not exist in the
    # container, and pyo3 then fails to build. Drop it for every cargo call.
    env = dict(os.environ)
    env.pop("VIRTUAL_ENV", None)
    env.setdefault("TMPDIR", str(SCRATCH))
    return env


def mutant_list() -> list[str]:
    """Every mutant cargo-mutants would run on this tree, one name per line."""
    out = subprocess.run(
        ["cargo", "mutants", "--list", *SELECT],
        cwd=REPO,
        env=cargo_env(),
        capture_output=True,
        text=True,
    )
    if out.returncode != 0:
        sys.exit(f"cargo mutants --list failed:\n{out.stderr}")
    return [ln for ln in out.stdout.splitlines() if ln.strip()]


def fingerprint() -> str:
    """Identify the tree a result can honestly be recorded against.

    NOT the mutant list. That was the first attempt and it is too weak: a
    mutant is named `file:line:col: replacement`, so editing anything that
    moves no mutant line — a comment, a string, a test body — leaves the list
    byte-identical while changing whether mutants are caught. Verified on
    2026-08-26 by appending a comment to `cancel.rs` and watching the sweep
    happily offer to resume.

    So: the content of every file git tracks. Source, tests, fixtures,
    Cargo.lock — everything that decides a verdict. Untracked files are out,
    because a new file reaches the build only through a tracked `mod` line,
    which is itself a change.

    The consequence is worth saying plainly: ANY edit starts a new sweep. A
    mutation result belongs to one tree, and there is no honest way to carry it
    to another. The old results stay under their own fingerprint.
    """
    listed = subprocess.run(
        ["git", "ls-files", "-z"], cwd=REPO, capture_output=True, text=True
    )
    if listed.returncode != 0:
        sys.exit("not a git checkout: there is no way to identify the tree.")
    h = hashlib.sha256()
    for name in sorted(f for f in listed.stdout.split("\0") if f):
        h.update(name.encode())
        h.update(b"\0")
        f = REPO / name
        h.update(f.read_bytes() if f.is_file() else b"<absent>")
        h.update(b"\0")
    return h.hexdigest()[:16]


# ── the durable store ────────────────────────────────────────────────────────


def store(fp: str) -> Path:
    """The directory holding one tree's sweep, created when it is missing."""
    d = STATE_DIR / fp
    d.mkdir(parents=True, exist_ok=True)
    return d


def load_state(d: Path) -> dict:
    """A sweep's recorded state, or an empty dict when none was saved yet."""
    f = d / "state.json"
    return json.loads(f.read_text(encoding="utf-8")) if f.exists() else {}


def save_state(d: Path, state: dict) -> None:
    """Write a sweep's state through a temporary file, so a crash never leaves half a file."""
    tmp = d / "state.json.tmp"
    tmp.write_text(json.dumps(state, indent=2, sort_keys=True), encoding="utf-8")
    tmp.replace(d / "state.json")


def load_results(d: Path) -> dict[str, str]:
    """name -> outcome, last write wins."""
    f = d / "results.jsonl"
    if not f.exists():
        return {}
    found: dict[str, str] = {}
    for line in f.read_text(encoding="utf-8").splitlines():
        if line.strip():
            rec = json.loads(line)
            found[rec["name"]] = rec["outcome"]
    return found


def append_results(d: Path, new: dict[str, str]) -> None:
    """Add verdicts to the results log, one JSON line per mutant."""
    with (d / "results.jsonl").open("a", encoding="utf-8") as fh:
        for name, outcome in sorted(new.items()):
            fh.write(json.dumps({"name": name, "outcome": outcome}) + "\n")


def harvest(out_dir: Path, known: set[str]) -> dict[str, str]:
    """Read a mutants.out directory, keeping only mutants still on the list.

    A result whose name is absent from the current list belongs to a tree this
    sweep is not measuring. Dropping it is the point: it is the one thing that
    would make a resumed sweep report a number about code that moved.
    """
    found: dict[str, str] = {}
    for outcome in OUTCOMES:
        f = out_dir / f"{outcome}.txt"
        if not f.exists():
            continue
        for line in f.read_text(encoding="utf-8").splitlines():
            name = line.strip()
            if name in known:
                found[name] = outcome
    return found


# ── how long a test run is allowed to take ──────────────────────────────────

# The command whose duration sizes the test timeout. It must be the SLOWEST
# suite cargo-mutants will run, because one timeout is used for every mutant.
BASELINE_TEST = ["cargo", "test", "--workspace", "--exclude", "muundo-python"]


def measure_baseline(args) -> float:
    """Time the unmutated suite, and refuse to sweep if it does not pass.

    WHY THIS IS NOT LEFT TO cargo-mutants. It sizes the timeout from a baseline
    it runs itself, and that baseline only builds the packages the CHUNK
    touches. A chunk of `cli` mutants measures 6 s and sets a 41 s timeout; the
    next chunk's mutants live in `core`, whose suite takes 80 s, so every one of
    them is cut short and recorded as a timeout — an hour of machine time per
    chunk, and not one verdict. That is what 451 of 760 results were on
    2026-08-26. Measuring the whole workspace once, here, is the fix.
    """
    cmd: list[str] = []
    if args.cores:
        cmd += ["taskset", "-c", args.cores]
    cmd += ["nice", "-n", "19", *BASELINE_TEST]
    print("timing the unmutated suite (this also proves it passes) …", flush=True)
    started = time.time()
    rc = subprocess.run(cmd, cwd=REPO, env=cargo_env(),
                        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode
    took = time.time() - started
    if rc != 0:
        sys.exit(f"the unmutated suite FAILS ({' '.join(BASELINE_TEST)}). "
                 "Every mutant would look caught. Fix the tests first.")
    print(f"  unmutated suite: {took:.0f}s")
    return took


# ── running ─────────────────────────────────────────────────────────────────


def shard_names(shard: int, shards: int) -> list[str]:
    """The mutants this chunk covers, asked of cargo-mutants itself.

    Nothing here guesses how a shard is sliced. The tool is asked, so the
    answer cannot drift from what it will actually run.
    """
    out = subprocess.run(
        ["cargo", "mutants", "--list", *SELECT, "--shard", f"{shard}/{shards}"],
        cwd=REPO, env=cargo_env(), capture_output=True, text=True,
    )
    if out.returncode != 0:
        sys.exit(f"cargo mutants --list --shard {shard}/{shards} failed:\n{out.stderr}")
    return [ln for ln in out.stdout.splitlines() if ln.strip()]


def run_shard(shard: int, shards: int, args, log: Path, timeout: int) -> tuple[int, Path]:
    """Run cargo-mutants on one chunk, its output appended to the log.

    Returns the exit code and the directory the chunk wrote its results to.
    """
    out_dir = SCRATCH / f"shard-{shard}"
    shutil.rmtree(out_dir, ignore_errors=True)
    cmd: list[str] = []
    if args.cores:
        cmd += ["taskset", "-c", args.cores]
    cmd += ["nice", "-n", "19", "cargo", "mutants", *SELECT]
    cmd += [
        "--shard", f"{shard}/{shards}",
        "--baseline", "skip",
        "-j", str(args.jobs),
        "--build-timeout", str(args.build_timeout),
        "--output", str(out_dir),
    ]
    cmd += ["--timeout", str(timeout)]
    with log.open("a", encoding="utf-8") as fh:
        fh.write(f"\n=== shard {shard}/{shards} :: {' '.join(cmd)}\n")
        fh.flush()
        proc = subprocess.Popen(cmd, cwd=REPO, env=cargo_env(), stdout=fh, stderr=fh)
        rc = proc.wait()
    # The exit code says nothing usable: cargo-mutants exits nonzero when it
    # FINDS survivors, which is a finished chunk. `outcomes.json` is no better,
    # because it is written after every mutant and so exists for a chunk that
    # was killed halfway. The caller decides, by counting.
    return rc, out_dir


def find_out(out_dir: Path) -> Path:
    """The `mutants.out` directory inside a chunk's output, wherever the tool put it."""
    inner = out_dir / "mutants.out"
    return inner if inner.exists() else out_dir


@dataclass
class Sweep:
    """One sweep being run: where it is stored and what every chunk shares."""

    d: Path
    state: dict
    done: set[int]
    known: set[str]
    log: Path
    timeout: int


def cmd_run(args) -> None:
    """Run the chunks still to do until the sweep is done, stopped or out of time."""
    names = mutant_list()
    fp = fingerprint()
    known = set(names)
    d = store(fp)
    state = open_sweep(d, fp, names, args.chunk)

    shards = state["shards"]
    done = set(state["done_shards"])
    todo = [k for k in range(shards) if k not in done]
    if not todo:
        print("nothing left to do — the sweep is complete.")
        return

    log = d / "sweep.log"
    stopping = install_stop_handler()
    sweep = Sweep(d, state, done, known, log, sweep_timeout(d, state, args))

    # The budget starts HERE, not at the top: on the first session the baseline
    # measurement is minutes of suite, and counting it would spend a short
    # budget before a single mutant runs.
    deadline = time.time() + args.minutes * 60 if args.minutes else None
    for k in todo:
        if not may_start_chunk(stopping, deadline):
            break
        if not run_chunk(sweep, k, args):
            break

    cmd_status(args)


def open_sweep(d: Path, fp: str, names: list[str], chunk: int) -> dict:
    """The state of this tree's sweep: resumed when recorded, started otherwise."""
    state = load_state(d)
    if not state:
        state = {
            "fingerprint": fp,
            "total": len(names),
            "chunk": chunk,
            "shards": max(1, -(-len(names) // chunk)),
            "done_shards": [],
            "select": SELECT,
        }
        (d / "mutants.list").write_text("\n".join(names) + "\n", encoding="utf-8")
        save_state(d, state)
        print(f"new sweep {fp}: {len(names)} mutants in {state['shards']} chunks")
    else:
        print(f"resuming sweep {fp}: {len(names)} mutants in {state['shards']} chunks")
    return state


def install_stop_handler() -> dict:
    """Turn SIGINT and SIGTERM into a request to stop after the current chunk.

    Returns the flag the loop reads before starting each chunk.
    """
    stopping = {"now": False}

    def on_signal(_sig, _frm):
        """Record the stop request; the running chunk is left to finish."""
        stopping["now"] = True
        print("\nstop requested — finishing after the current chunk", flush=True)

    signal.signal(signal.SIGINT, on_signal)
    signal.signal(signal.SIGTERM, on_signal)
    return stopping


def sweep_timeout(d: Path, state: dict, args) -> int:
    """The test timeout for every mutant: fixed by `--timeout`, or derived from the suite's time."""
    # Measured once per sweep. The fingerprint says the tree has not moved, so
    # a later session inherits the number rather than paying for it again.
    if "baseline_seconds" not in state:
        state["baseline_seconds"] = measure_baseline(args)
        save_state(d, state)
    timeout = args.timeout or max(60, int(state["baseline_seconds"] * args.timeout_multiplier))
    print(f"test timeout {timeout}s "
          f"({state['baseline_seconds']:.0f}s suite x {args.timeout_multiplier})")
    return timeout


def may_start_chunk(stopping: dict, deadline: float | None) -> bool:
    """False once a stop was requested or the time budget is spent."""
    if stopping["now"]:
        return False
    if deadline and time.time() > deadline:
        print("time budget spent — stopping cleanly.")
        return False
    return True


def mark_chunk_done(sweep: Sweep, k: int) -> None:
    """Record chunk *k* as finished, durably."""
    sweep.state["done_shards"] = sorted(sweep.done | {k})
    sweep.done.add(k)
    save_state(sweep.d, sweep.state)


def run_chunk(sweep: Sweep, k: int, args) -> bool:
    """Measure chunk *k*, or skip it when every mutant in it already has a verdict.

    Returns False when the chunk was interrupted, which ends the session.
    """
    shards = sweep.state["shards"]
    expected = set(shard_names(k, shards))
    if expected and expected <= set(load_results(sweep.d)):
        mark_chunk_done(sweep, k)
        print(f"chunk {k}/{shards} already measured — skipped")
        return True
    started = time.time()
    print(f"chunk {k}/{shards}, {len(expected)} mutants … (log: {sweep.log})", flush=True)
    _rc, out_dir = run_shard(k, shards, args, sweep.log, sweep.timeout)
    got = harvest(find_out(out_dir), sweep.known)
    if got:
        append_results(sweep.d, got)
    mins = (time.time() - started) / 60
    # A chunk is done when every mutant it covers has a verdict. Not when
    # the process exited without error, and not when its output directory
    # exists: both are true of a chunk that was killed halfway.
    if expected <= set(got) | set(load_results(sweep.d)):
        mark_chunk_done(sweep, k)
        miss = sum(1 for v in got.values() if v == "missed")
        print(f"  chunk {k} done in {mins:.0f} min: {len(got)} mutants, {miss} survived")
    else:
        print(f"  chunk {k} INTERRUPTED after {mins:.0f} min: "
              f"{len(got)} salvaged, it will run again")
        return False
    shutil.rmtree(out_dir, ignore_errors=True)
    return True


# ── reporting ───────────────────────────────────────────────────────────────


def cmd_status(_args) -> None:
    """Print how far this tree's sweep has got, or that there is none."""
    fp = fingerprint()
    d = STATE_DIR / fp
    if not (d / "state.json").exists():
        print_no_sweep(fp)
        return
    state = load_state(d)
    results = load_results(d)
    counts = {o: sum(1 for v in results.values() if v == o) for o in OUTCOMES}
    shards, done = state["shards"], len(state["done_shards"])
    pct = 100 * len(results) / state["total"] if state["total"] else 0
    print(f"sweep {fp} — {state['total']} mutants, chunks of ~{state['chunk']}")
    if "baseline_seconds" in state:
        print(f"  unmutated suite {state['baseline_seconds']:.0f}s")
    print(f"  chunks done   {done}/{shards}")
    print(f"  mutants done  {len(results)} ({pct:.0f}%)")
    for o in OUTCOMES:
        print(f"    {o:<9} {counts[o]}")
    if counts["missed"]:
        print_survivors_by_file(results)


def print_no_sweep(fp: str) -> None:
    """Say that this tree has no sweep, which other trees do, and what `run` would start."""
    others = [p.name for p in STATE_DIR.glob("*") if (p / "state.json").exists()]
    print(f"no sweep for this tree (fingerprint {fp}).")
    if others:
        print(f"  {len(others)} sweep(s) recorded for other trees: {', '.join(others)}")
        print("  they measured code that has since moved, so they are not resumed.")
    print(f"  `run` would start one: {len(mutant_list())} mutants.")


def print_survivors_by_file(results: dict[str, str]) -> None:
    """Count the surviving mutants per file, most first."""
    by_file: dict[str, int] = {}
    for name, outcome in results.items():
        if outcome == "missed":
            by_file[name.split(":")[0]] = by_file.get(name.split(":")[0], 0) + 1
    print("  survivors by file")
    for f, n in sorted(by_file.items(), key=lambda kv: -kv[1]):
        print(f"    {n:>4}  {f}")


def cmd_survivors(_args) -> None:
    """Print the name of every mutant that survived, sorted."""
    d = STATE_DIR / fingerprint()
    for name, outcome in sorted(load_results(d).items()):
        if outcome == "missed":
            print(name)


def main() -> None:
    """Parse the command line and run the chosen subcommand."""
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)

    r = sub.add_parser("run", help="run chunks until the budget is spent")
    r.add_argument("--minutes", type=int, default=0, help="stop after this long (0 = until done)")
    r.add_argument("--chunk", type=int, default=50, help="mutants per chunk (new sweeps only)")
    r.add_argument("--jobs", type=int, default=2, help="cargo-mutants -j")
    r.add_argument("--cores", default="", help="taskset core list, e.g. 4,5")
    r.add_argument("--timeout", type=int, default=0,
                   help="fixed test timeout in seconds; 0 derives it from the baseline")
    r.add_argument("--timeout-multiplier", type=float, default=6.0,
                   help="test timeout as a multiple of the unmutated suite")
    r.add_argument("--build-timeout", type=int, default=1200)
    r.set_defaults(func=cmd_run)

    s = sub.add_parser("status", help="what is done and what survived")
    s.set_defaults(func=cmd_status)

    v = sub.add_parser("survivors", help="list the surviving mutants")
    v.set_defaults(func=cmd_survivors)

    args = p.parse_args()
    args.func(args)


if __name__ == "__main__":
    main()
