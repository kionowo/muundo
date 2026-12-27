# What has been measured

Every number here was produced by a script in `scripts/`, against a repository
anybody can clone. Nothing is an estimate, and the commands are given so you can
disagree with them.

## Three instruments, three questions

| | The question | How |
|---|---|---|
| **Change evidence** | Did it name the declarations a commit touched? | git says which lines changed; `muundo diff` is checked against it |
| **Call edges** | Is an edge the edge the compiler compiled? | clang or rustc, compared **by file and line** so no name has to be matched |
| **Probes** | Does it see a declaration placed where the language makes it visible? | the source is twisted in a way chosen in advance, and only muundo's own two reports are read |

The third needs no second tool, which is why it reaches every language.

## The e2e bar, every corpus

`scripts/e2e_calls.py` holds every corpus the manifest marks `"e2e": true` to
one bar: **coverage ≥ 90 %** (of the calls the oracle places in the tree, the
share muundo names right), **precision ≥ 0.995** (of the in-tree targets
muundo places at the sites the oracle judges, the share it confirms: one strict
rate over muundo's answers, not over the oracle's expectations) and **no false
`outside`** (no call muundo says leaves the tree that the oracle saw land in
it). Every language with calls is on it, with three corpora at least; YAML has
no calls.

    scripts/corpus_fetch.py --root DIR
    scripts/e2e_calls.py --bin target/release/muundo --root DIR

Every oracle compiles or runs the code it reads, so the bench belongs in a
sandbox: `scripts/e2e_in_sandbox.sh target/release/muundo out.json [NAME …]`
runs it with the corpora writable, the toolchains readable and no network, and
says at its head what each toolchain needs there; `--stress` before the binary
runs the stress bench too. Whatever needs the network is done beforehand,
outside: a Kotlin corpus's jars, a Python environment, Composer's `vendor/`,
and a C++ build's `FetchContent` dependencies, which `scripts/corpus_cpp.py`
refuses to measure without. Run it as the account that owns the corpora: the
sandbox cannot write a tree another account owns, and every corpus whose oracle
writes beside it then reads NOT MEASURED. A Python corpus judged by its run
needs its environment first: `scripts/py_test_env.py NAME` makes it from binary
wheels, and runs none of the corpus's code.

The table is that command's output over the 50 corpora, with clean caches, each
part on the engine it was measured on:

| corpora | engine | measured |
|---|---|---|
| the twelve JavaScript, TypeScript, TSX and ArkTS corpora | v0.1.1 (`c8b0755`) | 2026-12-27 |
| the three C# corpora | `26f7bb6` | 2026-12-25 |
| the 35 others | `b3da094` | 2026-12-25 |

Between `b3da094` and v0.1.1 the engine changed in two places: the C#
extractor, and the TypeScript import resolver, which now follows a workspace
package's `exports` when `tsconfig` `paths` do not name it. The C# rows were
measured after the first change, the JavaScript-family rows after the second,
and no other language reaches either. On v0.1.1 the twelve JavaScript-family
rows read exactly as on `b3da094`, run directly and in the sandbox alike: the
only corpus of the twelve that declares `workspaces`, excalidraw, maps each of
its packages through `tsconfig` `paths`, which muundo already followed. Against
the table before it, one displayed row moved: Newtonsoft.Json coverage
94.4 % → 94.5 %; every other row reads as before. *precision* counts answers;
`precision_matched` is the matched-expectations figure, kept beside it for
comparison; *unconfirmed* is the answers at judged sites the oracle did not
confirm; `oracle_blind` the answers of a kind it cannot see by construction,
never scored. **45 of 50 hold**, the three PHP rows of
[PHP, by its own test run](#php-by-its-own-test-run) included: the five that do
not are under *What is left*, each with its cause.

| Language | corpus @ revision | coverage | precision (v3) | `precision_matched` | unconfirmed | `oracle_blind` | false `outside` | bar |
|---|---|---|---|---|---|---|---|---|
| C | cJSON @ `6d9f244` | 100.0 % | 1.0000 | 1.0000 | 0 | 0 | 0 | ✅ |
| C | lua @ `8cb93ba` | 97.1 % | 1.0000 | 1.0000 | 0 | 0 | 0 | ✅ |
| C | parson @ `ec53fb6` | 96.2 % | 1.0000 | 1.0000 | 0 | 0 | 0 | ✅ |
| C++ | fmt @ `4afd0e4` | 48.1 % | 0.9332 | 0.9923 | 180 | 23 | 0 | ❌ coverage, precision |
| C++ | leveldb @ `7ee830d` | 90.4 % | 0.9952 | 0.9983 | 25 | 39 | 0 | ✅ |
| C++ | snappy @ `9c28114` | 90.8 % | 0.9970 | 1.0000 | 2 | 0 | 0 | ✅ |
| C++ | tinyxml2 @ `8224e42` | 91.5 % | 0.9984 | 0.9995 | 3 | 30 | 0 | ✅ |
| Ada | PragmARC @ `f576930` | 93.3 % | 1.0000 | 1.0000 | 0 | 0 | 0 | ✅ |
| Ada | aaa @ `d47bfb2` | 94.4 % ⚠ 18/20 units | 1.0000 | 1.0000 | 0 | 0 | 0 | ✅ |
| Ada | ada-util @ `35b2b48` | 98.4 % ⚠ 193/223 units | 1.0000 | 1.0000 | 0 | 0 | 0 | ✅ |
| Java | commons-cli @ `03ff117` | 94.9 % | 0.9978 | 0.9978 | 12 | 0 | 0 | ✅ |
| Java | gson @ `854c825` | 95.0 % | 0.9998 | 0.9998 | 2 | 0 | 0 | ✅ |
| Java | jsoup @ `bcf9798` | 93.4 % | 0.9990 | 0.9990 | 20 | 0 | 0 | ✅ |
| C# | Newtonsoft.Json @ `52fa3ae` | 94.5 % | 0.9963 | 0.9963 | 68 | 0 | 0 | ✅ |
| C# | YamlDotNet @ `4f7e6e3` | 91.5 % | 0.9969 | 0.9969 | 16 | 0 | 0 | ✅ |
| C# | scriban @ `eb8d441` | 90.6 % | 0.9954 | 0.9955 | 32 | 0 | 0 | ✅ |
| Kotlin | KotlinPoet @ `189b465` | 90.4 % | 0.9960 | 0.9960 | 3 | 0 | 0 | ✅ |
| Kotlin | colormath @ `2d65049` | 92.1 % | 0.9954 | 0.9954 | 2 | 0 | 0 | ✅ |
| Kotlin | klaxon @ `1173bdc` | 92.3 % | 1.0000 | 1.0000 | 0 | 0 | 0 | ✅ |
| Kotlin | kotlin-result @ `0781879` | 100.0 % | 1.0000 | 1.0000 | 0 | 0 | 0 | ✅ |
| Go | cobra @ `adbc881` | 94.7 % | 1.0000 | 1.0000 | 0 | 0 | 0 | ✅ |
| Go | pflag @ `d26a4dc` | 100.0 % | 1.0000 | 1.0000 | 0 | 4 | 0 | ✅ |
| Go | uuid @ `2d3c2a9` | 98.2 % | 1.0000 | 1.0000 | 0 | 0 | 0 | ✅ |
| Rust | clap @ `4be5613` | 91.6 % | 0.9958 | 0.9991 | 9 | 3 | 0 | ✅ |
| Rust | pulldown-cmark @ `baa6ac7` | 93.1 % | 0.9982 | 0.9991 | 2 | 1 | 0 | ✅ |
| Rust | regex @ `80b9d14` | 90.4 % | 0.9975 | 0.9975 | 4 | 18 | 0 | ✅ |
| Rust | semver @ `280ebcb` | 93.1 % | 1.0000 | 1.0000 | 0 | 0 | 0 | ✅ |
| Rust | similar @ `96993d9` | 71.7 % | 0.9953 | 0.9968 | 3 | 2 | 0 | ❌ coverage |
| Rust | textwrap @ `07fdbbb` | 90.0 % | 1.0000 | 1.0000 | 0 | 1 | 0 | ✅ |
| Python | PyCG @ `8d5dc40` | 92.6 % | 1.0000 | 1.0000 | 0 | 0 | 0 | ✅ |
| Python | click @ `2247b35` | 91.4 % | 0.9990 | 1.0000 | 4 | 0 | 0 | ✅ |
| Python | jinja @ `5ef7011` | 85.7 % | 0.9983 | 0.9986 | 6 | 0 | 0 | ❌ coverage |
| Python | marshmallow @ `b762ea2` | 90.4 % | 0.9964 | 0.9982 | 12 | 0 | 0 | ✅ |
| Python | more-itertools @ `4aeb433` | 91.2 % | 0.9992 | 1.0000 | 1 | 0 | 0 | ✅ |
| Python | tomlkit @ `eddd27e` | 88.6 % | 1.0000 | 1.0000 | 0 | 0 | 0 | ❌ coverage |
| JavaScript | commander.js @ `ba6d13d` | 91.2 % | 0.9954 | 0.9954 | 23 | 0 | 0 | ✅ |
| JavaScript | express @ `7ef9844` | 93.6 % | 0.9990 | 0.9990 | 1 | 0 | 0 | ✅ |
| JavaScript | koa @ `a82feec` | 98.3 % | 1.0000 | 1.0000 | 0 | 0 | 0 | ✅ |
| TypeScript | immer @ `a42c121` | 94.6 % | 0.9959 | 0.9959 | 7 | 0 | 0 | ✅ |
| TypeScript | ky @ `0d59458` | 94.6 % | 0.9955 | 0.9955 | 14 | 0 | 0 | ✅ |
| TypeScript | superstruct @ `e414c8a` | 97.7 % | 1.0000 | 1.0000 | 0 | 0 | 0 | ✅ |
| TSX | cmdk @ `dd2250e` | 91.9 % | 1.0000 | 1.0000 | 0 | 0 | 0 | ✅ |
| TSX | excalidraw @ `ed10ac7` | 95.4 % | 0.9980 | 0.9980 | 34 | 0 | 0 | ✅ |
| TSX | react-hot-toast @ `e725d38` | 91.0 % | 1.0000 | 1.0000 | 0 | 0 | 0 | ✅ |
| ArkTS | applications_contacts @ `6be5a44` | 93.3 % | 1.0000 | 1.0000 | 0 | 0 | 0 | ✅ |
| ArkTS | applications_settings @ `3c76f7f` | 96.2 % | 0.9990 | 0.9990 | 13 | 0 | 0 | ✅ |
| ArkTS | photos @ `a2c9938` | 97.0 % | 1.0000 | 1.0000 | 0 | 0 | 0 | ✅ |

⚠ An oracle that compiles only some units gives the coverage of those units,
not the tree's, and the bench says so beside the figure rather than skip it.

PHP's three rows were measured in the same run: they are in
[PHP, by its own test run](#php-by-its-own-test-run).

**What is left.** Five corpora, one cause each:

| corpus | under the bar on | why |
|---|---|---|
| fmt | coverage 48.1 %, precision 0.9332 | it chooses among function templates of one name by the types of arguments muundo does not infer, and calls members on a receiver whose type is a template parameter, `ctx.out()` on a `FormatContext&`, which only an instantiation decides; where one function is defined in several `#if` branches muundo names none, the branch being the platform's. 180 answers at template sites clang did not confirm |
| similar | coverage 71.7 % | `old[i]` on a generic `Old: Index<usize>`: which impl runs is the caller's type argument's, and several in-tree types implement it; the source of the call does not choose one |
| jinja | coverage 85.7 % | `getattr(self, f"visit_{type(node).__name__}")`: the visitor method is chosen by the node's type at run time; naming every candidate read 0.9187 |
| tomlkit | coverage 88.6 % | callables each caller passes, called through a parameter: the target is the caller's, not the line's; naming them read 0.9867 |
| PHP-Parser | coverage 85.1 % | 604 calls at `$callback($this, $stackPos)`, one of 963 generated closures chosen by a rule number only the run knows; 88.6 % at most |

`--lsp "clangd --compile-commands-dir=<build>"` asks clangd for the calls
muundo leaves open and closes much of fmt's gap, except for calls written
inside a template, whose target only the instantiation decides: asked there,
clangd names the primary template where the build instantiates a
specialisation, and those answers are wrong.

## PHP, by its own test run

PHP has no compiler that names what a call reaches. What it has is its own
interpreter: each project's test suite is run under Xdebug's function trace,
which writes a line every time a function starts — its name, whether PHP or
the program declared it, and the file and line of the call. A helper loaded
before the suite asks PHP's reflection where each of those functions starts,
and the comparison with muundo is the one the Python run uses
(`scripts/corpus_python.py`): by file and line, on the calls the run made.

| corpus @ revision | tests run | coverage | precision (v3) | `precision_matched` | unconfirmed | `oracle_blind` | false `outside` | bar |
|---|---|---|---|---|---|---|---|---|
| monolog @ `3bed304` | 1 306 | 92.8 % | 0.9994 | 1.0000 | 2 | 6 | 0 | ✅ |
| ramsey-uuid @ `dc68191` | 2 022 | 91.2 % ¹ | 0.9985 | 1.0000 | 3 | 9 | 0 | ✅ |
| PHP-Parser @ `1ee86c8` | 1 940 | 85.1 % | 1.0000 | 1.0000 | 0 | 9 | 0 | ❌ coverage |

¹ **The denominator follows muundo's answer.** Where the run started an
override and muundo names the member it overrides — an interface's — the
expectation is rewritten as muundo wrote it, and two targets the run started
on one line that fold into one declaration count once:
`$uuid->toString()` at `tests/UuidTest.php:1383` ran `Lazy\LazyUuidFromString`'s
and `Uuid`'s, which muundo names `UuidInterface::toString`.

**What the run counts.** Only the calls a line writes: `f(`, `->m(`, `::m(`,
`new C`. A function PHP started for a line that names none — `(string) $x`
running `__toString`, `foreach` running `current`, a method nobody declares
running `__call` — is set aside, and so is one an internal function called
(`array_map($f, …)`). Mocks Mockery and php-mock write with `eval` have no
place in any source and are set aside as `generated`. `vendor/` is outside the
tree on both sides.

**Two spellings the run accepts**, both the source's: `$this->m()` written in a
parent class and run on a child is the parent's `m` when muundo names that, as
javac would; `new Standard()` running the constructor `Standard` inherits is
`Standard` itself. `new Token()`, for a `Token` that extends PHP's `PhpToken`
and declares no constructor, is the class the line names, not PHP's.

**What PHPDoc says was measured and is not read.** Read, `/** @var Uuid
$uuid */` took ramsey-uuid from 9 wrong targets to 76 — the value was a
`LazyUuidFromString`, which is no `Uuid` — and its precision to 0.9605. PHP does not check a doc
comment; muundo does not take one as evidence.

**What is left.** On PHP-Parser, 604 of the 5 294 calls the run placed in the
tree are made at one line, `$callback($this, $stackPos)` in
`lib/PhpParser/ParserAbstract.php`, which runs one of the 963 closures the
grammar generates, chosen by a rule number only the run knows. Naming them all
would add hundreds of targets the run never started, so they are not named,
and the corpus cannot reach 90 % without them: 88.6 % at most. On ramsey-uuid,
`call_user_func_array` with a method name the run computes, and deprecated
methods without `Hex` — `getClockSeqLow()` — that `UuidInterface` and its
parent `DeprecatedUuidInterface` do not declare, called on what
`Uuid::fromString()` returns, which two classes declare. The `*Hex` getters
and `getNumberConverter` ARE declared, by `DeprecatedUuidInterface`, and are
read.

    scripts/corpus_fetch.py --only PHP-Parser monolog ramsey-uuid
    scripts/e2e_calls.py --bin target/release/muundo --only PHP-Parser monolog ramsey-uuid --setup

## The stress bench: projects chosen to be hard

`scripts/e2e_calls.py --stress` measures the corpora marked `"stress": true`
and holds them to no bar: they are there to show where muundo breaks before a
user does. Each was chosen for what makes fmt hard — calls whose target only
the types of the arguments decide — or for code a macro writes.

| corpus | language | calls the oracle places in the tree | coverage | precision (v3) | `precision_matched` | unconfirmed | `oracle_blind` | false `outside` |
|---|---|---|---|---|---|---|---|---|
| spdlog @ `79524dd` (v1.17.0) | C++ | 1 933 | 61.6 % | 0.9843 | 0.9859 | 19 | 5 | 4 |
| nlohmann-json @ `55f9368` (v3.12.0) | C++ | 21 490 | 21.7 % ² | 0.9575 | 0.9957 | 213 | 2 | 28 |
| serde-derive @ `7fc3b4c` (v1.0.229) | Rust | 1 124 | 77.8 % | 0.9954 | 0.9966 | 4 | 24 | 0 |

Measured on the engine of `b3da094` (2026-12-25; no C# corpus is here, so it is
`26f7bb6`'s too), under protocol v3, with clean caches. A
`spdlog-build` configured without network holds no Catch2, and the oracle then
compiles 8 of the 33 units: delete it and configure again with network.

**fmt is not alone.** spdlog misses the same family: function templates
picked by argument type (`make_unique<…>`, `logger->info("…{}", i)`), the
fmt it bundles, constructions written with a namespace. nlohmann-json is the
far end: every call is a member of the class template `basic_json`, reached
through `using json = basic_json<>;`. A third copy of the class, in
`tests/abi/`, and the templates themselves are what is left.

² nlohmann-json's `NLOHMANN_JSON_NAMESPACE_BEGIN` is read as `namespace
nlohmann {`, the older release in `tests/abi/` is kept as its own, and of two
classes a qualified call may name, the one the includes reach is chosen.
spdlog's tests fetch Catch2 when they are configured, which the sandbox
cannot: its build is configured beforehand, with network.

**What a compiler cannot measure either.** serde's own `serde_core` and its
`test_suite` are not on the bench. A Rust library of generic code compiled
alone emits next to nothing — rustc generates a generic function only where a
crate uses it — so the oracle saw no call in `serde_core`; and the Rust
oracle reads a library target, which `serde_test_suite` has not. A header-only
C++ library has the same limit: only what the tests instantiate is seen.

## How the instrument reads, and what it does not say

### Of the calls whose target really IS in the tree, how many are named

One script produces every row — `scripts/corpus_score.py <language> <corpus>
<muundo> [<server>]` — because comparing per-language buckets by hand is how a
report comes out wrong. Each harness counts calls whose target is a LIBRARY
alongside calls that land in the tree, and reading the total as "what muundo
found" overstates the gap by half.

**`coverage`** is `named / (named + missed + wrong)`: of the edges that end
inside the tree, the share muundo names at the right declaration. **`left`** is
counted apart — a call whose target is outside the tree and that muundo said
so about, which answers a different question.

### What a site is, and where that is not enough

A call site is a FILE AND A LINE, which is all debug info gives. A line can
write several calls, and where both sides have answers left over that disagree
among themselves, no rule pairs them except by order — and order is not
evidence. Those are counted apart as **ambiguous** and judged neither way: 96
of fmt's sites, 57 of clap's, and 0 to 6 everywhere else. The harnesses that
read the source through a compiler's own API — TypeScript, Java, C#, Kotlin,
ArkTS — put the NAME the source writes in the key as well, and so almost never
reach it. Both sides read that name off the same line; it is not a name matched
between two vocabularies.

### The limit, and its size

muundo knows what a name holds where the source writes it, or where a call it
can place filled it. Two consequences of the rest, both measured:

* **Overload resolution.** C++ and Rust pick between same-named declarations by
  argument type. What is left of it after the ambiguous sites are set aside is
  27 of fmt's 1 819 compiled call sites and 8 of clap's 3 569, counted
  **against** muundo rather than excused.
* **Value flow.** Against the PyCG corpus muundo names 225 of the 243 reviewed
  pairs and none wrongly (`scripts/corpus_calls.py`).

### The other instruments

**The Python oracle RUNS the program.** `py_runtime_calls.py` is a measuring
instrument for this repository's own development, pointed at corpora chosen and
read beforehand, inside a container. `muundo analyze` executes nothing, ever,
in any language — that is the property the engine is built on, and nothing here
is wired into it.

**Python is measured twice, and the two say different things.** The PyCG
corpus is a catalogue of hard cases by construction — a fair test of the limit
and an unfair one of ordinary code. `scripts/py_runtime_calls.py` records what
the interpreter actually called while a project's own test suite ran, and
`scripts/corpus_python.py` compares muundo against that. It is the strongest
evidence there is for a call that HAPPENED, and it is silent about branches the
run never took, so only the sites it recorded are judged.

It also sees what no reader of the source can: a method found through
`__getattr__`, an object a test monkeypatched, the `__str__` that `str(x)`
runs. Those are recorded apart and not judged: the run files each call as
`written` (the line's own `CALL` reached it), `via` (something the line
called started it) or `implicit` (no call started it), and only `written`
counts; a call from the package into its test suite is a substitution the
run made, set aside the same way.

Change evidence is `recall / precision` over the declarations git says changed:
**384 commits and 1 265 declarations in all, with nothing excluded from the
count**. *Precision* on call edges means an edge called `in_tree` really is one;
*honesty* means that of the calls it did not place, it said it could not place
them rather than placing them wrongly. **16 832 probes across 22 projects;
every law held.**

All thirteen have a compiler to answer for them; PHP, the fourteenth, has
none and is measured by its own test run, in [PHP, by its own test
run](#php-by-its-own-test-run). Two answer through what
they WRITE rather than through an API: `kotlinc` keeps a line-number table and
a source name in every class, which `javap -c -l -p` prints, and GNAT writes
its cross-references into an `.ali` file, where a reference marked `s` is a
subprogram call. ArkTS is measured
on the files the TypeScript checker can READ: its declarative ArkUI body —
`build() { Column() { Text(this.name) } }` — is not TypeScript at all, so the
tree is handed over with `.ets` renamed to `.ts` and only the files that parse
with no syntax error are read back. In a HarmonyOS application that is the
models, the services and the utilities; the screens are covered by the probes.

YAML is supported and is not in this table: it has no declarations and no
calls, so none of the three instruments has a question to ask of it.

### Asking a compiler instead

`--lsp <command>` asks a language server about the calls reading the source
cannot place. Every language muundo speaks has a server it can drive: clangd (C,
C++), rust-analyzer, pyright, typescript-language-server (TypeScript, TSX,
ArkTS, JavaScript), gopls, jdtls, ada_language_server, kotlin-language-server
and OmniSharp. jdtls needs JDK 25: started on 21 it fails `initialize` with an
OSGi `Require-Capability` error, and muundo then reports `unavailable` and
changes not one edge, which is the right behaviour and looks exactly like a
server that added nothing. The Kotlin and C# servers need the project's build
model open, and place nothing where it has not opened.

**The command is the whole configuration**, arguments included, because that
is how a server is told where the project is —
`--lsp "ada_language_server --config als.json"`. It costs what muundo otherwise
does not: a project the server can open. Where it cannot be started, the
provenance says so in the server's own words and not one edge changes.

It also **changes the snapshot id**, because the server's identity joins the
hashed inputs — two runs under different toolchains are two analyses and must
not share an id. A report made this way cannot be replayed by `verify` on a
machine without the same server, and the verdict says `resolver_absent`
rather than comparing against a weaker analysis. Every edge a server placed
carries `resolved_by`. The server is asked first about the calls nothing
placed, and the resolver note reads `N placed, M confirmed`: `placed` counts
only what its answer changed.

Neither the overload limit nor the value-flow limit is a defect to fix within this
design. `undetermined` exists to say so per edge, and it is the honest majority: across six trees and six languages,
`in_tree` is 8–19 % of call edges, `outside` 0–25 %, and `undetermined` the
rest.

### Reproduce

```sh
scripts/corpus_fetch.py [--check]                 # the corpora, at the revisions scripts/corpora.json pins
scripts/corpus_change.py <repo> --commits 25      # any git repository
scripts/corpus_c.py      <tree>                   # C, against clang
scripts/corpus_cpp.py    <tree> --include <dir>   # C++, against clang
scripts/corpus_rust.py   <crate>                  # Rust, against rustc
scripts/corpus_go.py     <module>                 # Go, against x/tools callgraph
scripts/corpus_ts.py     <tree>                   # TS/JS, against the tsc checker
scripts/corpus_java.py   <tree>                   # Java, against javac
scripts/corpus_csharp.py <tree>                   # C#, against Roslyn
scripts/corpus_arkts.py  <tree>                   # ArkTS, against tsc
scripts/corpus_kotlin.py <tree> --classes <dir>   # Kotlin, against its bytecode
scripts/corpus_ada.py    <tree>                   # Ada, against GNAT's cross-references
scripts/corpus_calls.py  PyCG/micro-benchmark/snippets
scripts/py_runtime_calls.py <tree> <calls.json> pytest -q tests   # Python: record what its tests call
scripts/corpus_python.py <tree> --calls <calls.json>              # … and compare muundo with that
scripts/php_runtime_calls.py <tree> <calls.json> vendor/bin/phpunit  # PHP: record what its tests call, under Xdebug
scripts/corpus_php.py    <tree> --calls <calls.json> --tests tests  # … and compare muundo with that
scripts/corpus_probe.py  <tree> --lang <language> [--kind member]
scripts/e2e_calls.py     --bin target/release/muundo [--setup]    # every corpus marked "e2e", against its bar
```

### What these numbers do not say

A `1.000` over 25 commits of one repository means muundo named the right
declarations there. It is enough to find defects — it found eleven — and it is
not a rate to quote about your code.

A held probe means the machinery answers when a declaration is placed where the
language makes it visible. Only a compiler oracle says a project's own calls are
all resolved. All thirteen now have one.

