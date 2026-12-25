#!/usr/bin/env python3
"""Every rule added on 2026-09-29, checked against a program that RUNS.

    scripts/rule_proofs.py [--bin ./target/release/muundo]

Each case is a small program that prints which function each call reached. The
program is compiled where its language needs it, run, and its output is shown —
and must match a reviewed stdout trace. The per-line target expectations remain
reviewed assertions, not automatically reconstructed dynamic call edges. Muundo
then analyses the same tree and its reviewed line groups are compared:

* **right** — it named a function the program really calls there;
* **abstained** — it named nothing in the tree, which is always allowed;
* **WRONG** — it named something the site never calls. The only outcome that
  fails, and the one no corpus percentage can see, because those count
  caller/callee PAIRS and a pair survives a site answering for the wrong one.

`expect` maps a line of the entry file to every target that line may reach.
Multiple expressions on one line are not distinguished by this harness. `[]`
means the line must reach nothing in the tree.
"""
import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

# Every case: the files, how to build and run it, and what each answered line may
# name. A suffix is matched against the end of muundo's qualified name.
CASES = [
    {
        "name": "an import path binds no name, and the field's type answers",
        "entry": "App.ts",
        "files": {
            "App.cursor.ts": "export class AppCursor {\n"
            "  set(kind: string): string {\n"
            "    console.log('AppCursor.set');\n"
            "    return kind;\n"
            "  }\n"
            "}\n",
            "App.ts": "import { AppCursor } from './App.cursor';\n"
            "\n"
            "export class App {\n"
            "  public cursor: AppCursor = new AppCursor();\n"
            "  run(): void {\n"
            "    this.cursor.set('pointer');\n"
            "  }\n"
            "}\n"
            "\n"
            "new App().run();\n",
        },
        "lang": "ts",
        "stdout": ['AppCursor.set'],
        "expect": {6: ["App.cursor.ts::AppCursor::set"]},
    },
    {
        "name": "an object of helpers keeps the name it is bound to",
        "entry": "main.js",
        "files": {
            "main.js": "const Regex = {\n"
            "  build: (s) => {\n"
            "    console.log('Regex.build');\n"
            "    return s;\n"
            "  },\n"
            "};\n"
            "\n"
            "function build(s) {\n"
            "  console.log('free build');\n"
            "  return s;\n"
            "}\n"
            "\n"
            "Regex.build('x');\n"
            "build('y');\n",
        },
        "lang": "js",
        "stdout": ['Regex.build', 'free build'],
        "expect": {13: ["main.js::Regex::build"], 14: ["main.js::build"]},
    },
    {
        "name": "a property assigned a function is under its object",
        "entry": "main.js",
        "files": {
            "main.js": "const Module = {};\n"
            "\n"
            "function abort(what) {\n"
            "  console.log('free abort');\n"
            "  return what;\n"
            "}\n"
            "\n"
            "Module.abort = function () {\n"
            "  console.log('Module.abort');\n"
            "  return 0;\n"
            "};\n"
            "\n"
            "abort('x');\n"
            "Module.abort();\n",
        },
        "lang": "js",
        "stdout": ['free abort', 'Module.abort'],
        "expect": {13: ["main.js::abort"], 14: ["main.js::Module::abort"]},
    },
    {
        "name": "a barrel republishes what it lists, and what it stars",
        "entry": "main.ts",
        "files": {
            "scene/normalize.ts": "export const getNormalizedZoom = (z: number): number => {\n"
            "  console.log('normalize.getNormalizedZoom');\n"
            "  return z;\n"
            "};\n",
            "scene/scrollbars.ts": "export const getScrollbars = (): number => {\n"
            "  console.log('scrollbars.getScrollbars');\n"
            "  return 0;\n"
            "};\n",
            "scene/index.ts": "export * from './scrollbars';\n"
            "export { getNormalizedZoom } from './normalize';\n",
            "main.ts": "import { getNormalizedZoom, getScrollbars } from './scene';\n"
            "\n"
            "getNormalizedZoom(1);\n"
            "getScrollbars();\n",
        },
        "lang": "ts",
        "stdout": ['normalize.getNormalizedZoom', 'scrollbars.getScrollbars'],
        "expect": {
            3: ["scene/normalize.ts::getNormalizedZoom"],
            4: ["scene/scrollbars.ts::getScrollbars"],
        },
    },
    {
        "name": "an indexed access type names a member",
        "entry": "main.ts",
        "files": {
            "mgr.ts": "export class ActionManager {\n"
            "  renderAction(name: string): string {\n"
            "    console.log('ActionManager.renderAction');\n"
            "    return name;\n"
            "  }\n"
            "}\n",
            "main.ts": "import { ActionManager } from './mgr';\n"
            "\n"
            "const Panel = ({\n"
            "  renderAction,\n"
            "}: {\n"
            "  renderAction: ActionManager['renderAction'];\n"
            "}): string => {\n"
            "  return renderAction('sendToBack');\n"
            "};\n"
            "\n"
            "const held = new ActionManager();\n"
            "Panel({ renderAction: held.renderAction.bind(held) });\n",
        },
        "lang": "ts",
        "stdout": ['ActionManager.renderAction'],
        "expect": {8: ["mgr.ts::ActionManager::renderAction"]},
    },
    {
        "name": "a nullable union is still the type",
        "entry": "main.ts",
        "files": {
            "mgr.ts": "export class Manager {\n"
            "  run(): number {\n"
            "    console.log('Manager.run');\n"
            "    return 1;\n"
            "  }\n"
            "}\n",
            "main.ts": "import { Manager } from './mgr';\n"
            "\n"
            "function go(m: Manager | null): number {\n"
            "  return m ? m.run() : 0;\n"
            "}\n"
            "\n"
            "go(new Manager());\n",
        },
        "lang": "ts",
        "stdout": ['Manager.run'],
        "expect": {4: ["mgr.ts::Manager::run"]},
    },
    {
        "name": "the head of a receiver path may be the type",
        "entry": "main.ts",
        "files": {
            "files.ts": "export class FileManager {\n"
            "  getFiles(ids: string[]): string[] {\n"
            "    console.log('FileManager.getFiles');\n"
            "    return ids;\n"
            "  }\n"
            "}\n",
            "local.ts": "import { FileManager } from './files';\n"
            "\n"
            "export class LocalData {\n"
            "  static fileStorage = new FileManager();\n"
            "  static flush(): number {\n"
            "    return 1;\n"
            "  }\n"
            "}\n",
            "main.ts": "import { LocalData } from './local';\n"
            "\n"
            "LocalData.fileStorage.getFiles(['a']);\n",
        },
        "lang": "ts",
        "stdout": ['FileManager.getFiles'],
        "expect": {3: ["files.ts::FileManager::getFiles"]},
    },
    {
        "name": "a browser global carries its type",
        "entry": "main.ts",
        "files": {
            "app.ts": "export class ActionManager {\n"
            "  executeAction(name: string): string {\n"
            "    console.log('ActionManager.executeAction');\n"
            "    return name;\n"
            "  }\n"
            "}\n"
            "\n"
            "class App {\n"
            "  actionManager: ActionManager = new ActionManager();\n"
            "  refreshEditorInterface(): number {\n"
            "    console.log('App.refreshEditorInterface');\n"
            "    return 1;\n"
            "  }\n"
            "}\n"
            "\n"
            "declare global {\n"
            "  interface Window {\n"
            "    h: {\n"
            "      app: InstanceType<typeof App>;\n"
            "      count: number;\n"
            "    };\n"
            "  }\n"
            "}\n"
            "\n"
            "export default App;\n",
            "main.ts": "import App from './app';\n"
            "\n"
            "(globalThis as unknown as { window: unknown }).window = {\n"
            "  h: { app: new App(), count: 0 },\n"
            "};\n"
            "const { h } = window;\n"
            "\n"
            "h.app.refreshEditorInterface();\n"
            "h.app.actionManager.executeAction('undo');\n",
        },
        "lang": "ts",
        "stdout": ['App.refreshEditorInterface', 'ActionManager.executeAction'],
        "expect": {
            8: ["app.ts::App::refreshEditorInterface"],
            9: ["app.ts::ActionManager::executeAction"],
        },
    },
    {
        "name": "an operator used as syntax is a call",
        "entry": "main.cc",
        "files": {
            "main.cc": "#include <cstdio>\n"
            "\n"
            "struct Cursor {\n"
            "  int at;\n"
            "  int operator*() const {\n"
            "    printf(\"Cursor::operator*\\n\");\n"
            "    return at;\n"
            "  }\n"
            "  Cursor& operator++() {\n"
            "    printf(\"Cursor::operator++\\n\");\n"
            "    return *this;\n"
            "  }\n"
            "  int operator[](int n) const {\n"
            "    printf(\"Cursor::operator[]\\n\");\n"
            "    return at + n;\n"
            "  }\n"
            "};\n"
            "\n"
            "int main() {\n"
            "  Cursor c{1};\n"
            "  int held = *c;\n"
            "  ++c;\n"
            "  int more = c[2];\n"
            "  int* raw = &held;\n"
            "  int plain = *raw;\n"
            "  printf(\"%d\\n\", held + more + plain);\n"
            "  return 0;\n"
            "}\n",
        },
        "lang": "cpp",
        "stdout": ['Cursor::operator*', 'Cursor::operator++', 'Cursor::operator[]', '5'],
        "expect": {
            21: ["main.cc::Cursor::operator*"],
            22: ["main.cc::Cursor::operator++"],
            23: ["main.cc::Cursor::operator[]"],
            25: [],
        },
    },
    {
        "name": "a factory hands back a function",
        "entry": "main.py",
        "files": {
            "main.py": "def handler():\n"
            "    print('handler')\n"
            "\n"
            "\n"
            "def make():\n"
            "    return handler\n"
            "\n"
            "\n"
            "held = make()\n"
            "held()\n",
        },
        "lang": "py",
        "stdout": ['handler'],
        "expect": {10: ["main.py::handler"]},
    },
    {
        "name": "a for loop is two calls",
        "entry": "main.py",
        "files": {
            "main.py": "def handler():\n"
            "    print('handler')\n"
            "\n"
            "\n"
            "class Cls:\n"
            "    def __iter__(self):\n"
            "        print('Cls.__iter__')\n"
            "        self.done = False\n"
            "        return self\n"
            "\n"
            "    def __next__(self):\n"
            "        print('Cls.__next__')\n"
            "        if self.done:\n"
            "            raise StopIteration\n"
            "        self.done = True\n"
            "        return handler\n"
            "\n"
            "\n"
            "for step in Cls():\n"
            "    step()\n",
        },
        "lang": "py",
        "stdout": ['Cls.__iter__', 'Cls.__next__', 'handler', 'Cls.__next__'],
        "expect": {
            19: ["main.py::Cls::__iter__", "main.py::Cls::__next__", "main.py::Cls"],
            20: ["main.py::handler"],
        },
    },
]


def python_control_flow_case(name, body):
    """An executed counterexample: the final dispatch reaches a, never b."""
    source = 'def a():\n    print("a")\ndef b():\n    print("b")\n' + body
    return {
        "name": name, "entry": "main.py", "lang": "py",
        "files": {"main.py": source}, "stdout": ["a"],
        "expect": {len(source.splitlines()): ["main.py::a"]},
    }


CASES += [
    python_control_flow_case("an empty for loop cannot overwrite a slot",
        'd = {"k": a}\nfor i in []:\n    d = {"k": b}\nd["k"]()\n'),
    python_control_flow_case("a false while loop cannot overwrite a slot",
        'd = {"k": a}\nwhile False:\n    d = {"k": b}\nd["k"]()\n'),
    python_control_flow_case("an exception skips the remaining assignments",
        'd = {"k": a}\ntry:\n    raise ValueError()\n    d = {"k": b}\nexcept ValueError:\n    pass\nd["k"]()\n'),
    python_control_flow_case("break skips the remaining assignments",
        'for i in [0]:\n    d = {"k": a}\n    break\n    d = {"k": b}\nd["k"]()\n'),
]



def commonjs_chain_case():
    """An alias and eight forwarding files still refer to the explicit export."""
    files = {
        "main.js": "const renamed = require('./hop0');\nrenamed.etag();\n",
        "utils.js": "function actual() { console.log('actual'); }\nexports.etag = actual;\n",
    }
    for number in range(8):
        target = "utils" if number == 7 else f"hop{number + 1}"
        files[f"hop{number}.js"] = f"module.exports = require('./{target}');\n"
    return {
        "name": "CommonJS follows an explicit renamed export through eight modules",
        "entry": "main.js", "lang": "js", "files": files,
        "stdout": ["actual"], "expect": {2: ["utils.js::actual"]},
    }


CASES.append(commonjs_chain_case())


def mutated_commonjs_case(name, effect):
    """Node executes the replacement; the original exported function is wrong."""
    source = (
        "const api = require('./utils');\n"
        "function replacement() { console.log('replacement'); }\n"
        + effect + "\napi.etag();\n"
    )
    return {
        "name": name, "entry": "main.js", "lang": "js",
        "files": {
            "main.js": source,
            "utils.js": "function actual() { console.log('actual'); } exports.etag = actual;\n",
        },
        "stdout": ["replacement"], "expect": {4: ["main.js::replacement"]},
    }


CASES += [
    mutated_commonjs_case("a CommonJS property is replaced", "api.etag = replacement;"),
    mutated_commonjs_case("an alias mutates the imported module", "const alias = api; alias.etag = replacement;"),
    mutated_commonjs_case("an argument exposes the imported module", "function mutate(x) { x.etag = replacement; } mutate(api);"),
    mutated_commonjs_case("a deleted property is replaced", "delete api.etag; api.etag = replacement;"),
    {
        "name": "an overload is told by what the call passes",
        "entry": "Main.java",
        "files": {
            "Main.java": "public class Main {\n"
            "  static void f(int x) { System.out.println(\"f(int)\"); }\n"
            "  static void f(String s) { System.out.println(\"f(String)\"); }\n"
            "  static void f(int a, int b) { System.out.println(\"f(int,int)\"); }\n"
            "  static void g(Base b) { System.out.println(\"g(Base)\"); }\n"
            "  static void g(Sub s) { System.out.println(\"g(Sub)\"); }\n"
            "  public static void main(String[] args) {\n"
            "    String word = \"w\";\n"
            "    Sub sub = new Sub();\n"
            "    f(1);\n"
            "    f(\"s\");\n"
            "    f(1, 2);\n"
            "    f(word);\n"
            "    g(sub);\n"
            "  }\n"
            "}\n"
            "class Base {}\n"
            "class Sub extends Base {}\n",
        },
        "lang": "java",
        "stdout": ["f(int)", "f(String)", "f(int,int)", "f(String)", "g(Sub)"],
        "expect": {
            10: ["Main.java::Main::f@2"],
            11: ["Main.java::Main::f@3"],
            12: ["Main.java::Main::f@4"],
            13: ["Main.java::Main::f@3"],
            # `Sub extends Base` is written here: Java picks the most specific,
            # and so does muundo once the hierarchy says which that is.
            14: ["Main.java::Main::g@6"],
        },
    },
    {
        "name": "an awaited call is not the promise the call returned",
        "entry": "main.ts",
        "files": {
            "main.ts": "class Promised {\n"
            "  text(): string { return 'Promised.text'; }\n"
            "}\n"
            "class Real {\n"
            "  text(): string { return 'Real.text'; }\n"
            "}\n"
            "async function get(): Promise<Real> { return new Real(); }\n"
            "async function main() {\n"
            "  const r = await get();\n"
            "  console.log(r.text());\n"
            "}\n"
            "main();\n",
        },
        "lang": "ts",
        "stdout": ["Real.text"],
        # The awaited value is a `Real`; naming `Promised::text` from the
        # spelling of `get` would be the false edge this rule exists to refuse.
        "expect": {10: ["main.ts::Real::text"]},
    },
    {
        "name": "a call on a typed parameter reaches what the caller passed",
        "entry": "main.ts",
        "files": {
            "main.ts": "function a() { console.log('a'); }\n"
            "function b() { console.log('b'); }\n"
            "function run(cb: () => void) {\n"
            "  cb();\n"
            "}\n"
            "run(a);\n"
            "run(b);\n",
        },
        "lang": "ts",
        "stdout": ["a", "b"],
        # Two callers pass two functions: the call reaches the PARAMETER, which
        # the report says with `resolution: parameter`, never `a` or `b`.
        "expect": {4: []},
    },
    {
        "name": "a Rust string literal is a str",
        "entry": "main.rs",
        "files": {
            "main.rs": "pub struct Str;\n"
            "impl From<String> for Str {\n"
            "    fn from(_name: String) -> Self { println!(\"from String\"); Str }\n"
            "}\n"
            "impl From<&'static str> for Str {\n"
            "    fn from(_name: &'static str) -> Self { println!(\"from str\"); Str }\n"
            "}\n"
            "fn main() {\n"
            "    let _ = Str::from(\"Commands\");\n"
            "    let _ = Str::from(String::new());\n"
            "}\n",
        },
        "lang": "rs",
        "stdout": ["from str", "from String"],
        "expect": {9: ["main.rs::Str::from@6"], 10: ["main.rs::Str::from@3", "main.rs::Str::from"]},
    },

    {
        "name": "a call on a local holding a callable value names the local",
        "entry": "main.ts",
        "files": {
            "main.ts": "type Inst = { (n: number): string; make: () => Inst };\n"
            "function create(): Inst {\n"
            "  const f = ((n: number) => 'inst' + n) as Inst;\n"
            "  f.make = create;\n"
            "  return f;\n"
            "}\n"
            "function run() {\n"
            "  const api = create();\n"
            "  console.log(api(1));\n"
            "  const second = api.make();\n"
            "  console.log(second(2));\n"
            "}\n"
            "run();\n",
        },
        "lang": "ts",
        "stdout": ["inst1", "inst2"],
        # The value `api` holds has a call signature and no name: the report
        # says `local`, and draws no in-tree edge to `create` or anything else.
        "expect": {9: [], 11: []},
    },
    {
        "name": "a typed call at the end of a multi-line chain is on its own line",
        "entry": "main.ts",
        "files": {
            "inst.ts": "export type RP = { json: { <J>(): J } };\n"
            "export type Inst = { get: (u: string) => RP };\n"
            "export function createInstance(): Inst {\n"
            "  return { get: (_u) => ({ json: (() => 'body') as RP['json'] }) };\n"
            "}\n"
            "const ky = createInstance();\n"
            "export default ky;\n",
            "main.ts": "import ky from './inst.js';\n"
            "async function main() {\n"
            "  const body = await ky\n"
            "    .get('u')\n"
            "    .json<string>();\n"
            "  console.log(body);\n"
            "}\n"
            "main();\n",
        },
        "lang": "ts",
        "stdout": ["body"],
        "expect": {4: ["inst.ts::Inst::get"], 5: ["inst.ts::RP::json"], 3: []},
    },
    {
        "name": "a Go range variable holds an element of what it ranges over",
        "entry": "main.go",
        "files": {
            "main.go": "package main\n"
            "\n"
            "import \"fmt\"\n"
            "\n"
            "type Command struct {\n"
            "\tname     string\n"
            "\tcommands []*Command\n"
            "}\n"
            "\n"
            "func (c *Command) Commands() []*Command { return c.commands }\n"
            "func (c *Command) Name() string          { return c.name }\n"
            "\n"
            "type byName []*Command\n"
            "\n"
            "func (s byName) First() string { return s[0].Name() }\n"
            "\n"
            "func main() {\n"
            "\troot := &Command{name: \"root\", commands: []*Command{{name: \"a\"}, {name: \"b\"}}}\n"
            "\tfor _, sub := range root.Commands() {\n"
            "\t\tfmt.Println(sub.Name())\n"
            "\t}\n"
            "\tcmds := root.Commands()\n"
            "\tfmt.Println(cmds[1].Name())\n"
            "\tfmt.Println(byName(cmds).First())\n"
            "}\n",
        },
        "lang": "go",
        "stdout": ["a", "b", "b", "a"],
        # Line 15 is `s[0].Name()` on `byName`, whose declaration DOES spell
        # its element: `type byName []*Command`. The last `a` of the trace is
        # that call running `Command::Name`. It read `[]` — "nothing may be
        # claimed" — and called the one right answer there WRONG.
        "expect": {
            19: ["main.go::Command::Commands"],
            20: ["main.go::Command::Name"],
            23: ["main.go::Command::Name"],
            15: ["main.go::Command::Name"],
        },
    },

]

def the_typescript_compiler(environ=None):
    """The `tsc` script to run: beside this file if `npm install` put one
    there, else in a `NODE_PATH` entry, else in the corpora's own
    `~/corpus/.tools/tsc/node_modules` — where `corpus_ts.py` and
    `e2e_in_sandbox.sh` already look.

    ONLY `scripts/node_modules` WAS EVER TRIED, and nothing installs it: on a
    machine set up as `docs/MEASUREMENTS.md` says, every TypeScript case
    failed `MODULE_NOT_FOUND` before muundo was asked anything — nine of the
    ten failed executions, read as traces that did not match.
    """
    environ = os.environ if environ is None else environ
    corpus = os.path.expanduser(environ.get("MUUNDO_CORPUS_ROOT", "~/corpus"))
    places = [str(Path(__file__).resolve().parent / "node_modules")]
    places += [p for p in environ.get("NODE_PATH", "").split(os.pathsep) if p]
    places.append(os.path.join(corpus, ".tools", "tsc", "node_modules"))
    found = [os.path.join(p, "typescript", "bin", "tsc") for p in places]
    return next((tsc for tsc in found if os.path.exists(tsc)), found[0])


TSC = ["node", the_typescript_compiler(), "--target", "es2020", "--module", "commonjs",
       "--lib", "es2020,dom", "--skipLibCheck", "--outDir"]


def build_and_run(case, root, aside):
    """Compile where the language needs it, run, and hand back what it printed.

    NOTHING a build produces may land in `root`: muundo analyses that tree, and
    `tsc --outDir out` wrote its JavaScript beside the TypeScript, so every
    declaration existed twice and half the answers went ambiguous. The harness
    measured its own output before this — which is the failure this whole file
    exists to catch, found in the harness rather than the tool.
    """
    lang, entry = case["lang"], case["entry"]
    if lang == "ts":
        sources = sorted(p for p in case["files"] if p.endswith(".ts"))
        run_it(TSC + [aside] + sources, root)
        return run_it(["node", entry.replace(".ts", ".js")], aside)
    if lang == "cpp":
        binary = os.path.join(aside, "run")
        run_it(["g++", "-std=c++17", "-o", binary, entry], root)
        return run_it([binary], root)
    if lang == "java":
        sources = sorted(p for p in case["files"] if p.endswith(".java"))
        run_it(["javac", "-d", aside] + sources, root)
        return run_it(["java", "-cp", aside, entry[: -len(".java")]], root)
    if lang == "rs":
        binary = os.path.join(aside, "run")
        run_it(["rustc", "--edition", "2021", "-o", binary, entry], root)
        return run_it([binary], root)
    if lang == "go":
        env = dict(os.environ, GOFLAGS="-mod=mod", GO111MODULE="off", GOCACHE=os.path.join(aside, "gocache"))
        return run_it(["go", "run", entry], root, env=env)
    return run_it({"js": ["node", entry], "py": ["python3", entry]}[lang], root)


def run_it(command, cwd, env=None):
    """Require a successful, bounded execution and return its standard output."""
    done = subprocess.run(command, cwd=cwd, capture_output=True, text=True,
                          check=True, timeout=120, env=env)
    return done.stdout


def answered(binary, root, entry):
    """Every in-tree target muundo named in the entry file, by line."""
    done = subprocess.run(
        [os.path.abspath(binary), "analyze", "--root", root, "--output", "compact"],
        capture_output=True, text=True, check=True, timeout=120,
    )
    report = json.loads(done.stdout)["data"]
    by_line = {}
    for edge in report["call_edges"]:
        if edge["file_path"] != entry or edge.get("resolution") != "in_tree":
            continue
        # The callee, and the overload's own line where the edge names one:
        # `Main.java::Over::f@3`.
        named = edge["callee"]
        if edge.get("declaration_line") is not None:
            named += f"@{edge['declaration_line']}"
        by_line.setdefault(edge["line_number"], []).append(named)
    return by_line


def fits(said, allowed):
    """Does an answer satisfy one expectation?

    An expectation ending in `@line` demands THAT overload; one without accepts
    the name whichever declaration line, if any, the edge carries.
    """
    if "@" in allowed:
        return said.endswith(allowed)
    return said.split("@")[0].endswith(allowed)


def judge(expect, by_line):
    """Per line: right, abstained, or a target the site never calls."""
    verdicts = []
    for line, allowed in sorted(expect.items()):
        said = by_line.get(line, [])
        stray = [c for c in said if not any(fits(c, a) for a in allowed)]
        if stray:
            verdicts.append((line, "WRONG", stray))
        elif said or not allowed:
            # Nothing said where nothing may be said is the right answer, not a gap.
            verdicts.append((line, "right", said))
        else:
            verdicts.append((line, "abstained", allowed))
    return verdicts


def run_case(case, binary):
    """One case: what it really printed, and what muundo answered."""
    root = tempfile.mkdtemp(prefix="muundo-rule-proof-")
    aside = tempfile.mkdtemp(prefix="muundo-rule-build-")
    try:
        for path, body in case["files"].items():
            full = os.path.join(root, path)
            os.makedirs(os.path.dirname(full), exist_ok=True)
            with open(full, "w", encoding="utf-8") as handle:
                handle.write(body)
        printed = build_and_run(case, root, aside)
        if printed.splitlines() != case["stdout"]:
            raise ValueError(f"Runtime trace mismatch: {printed.splitlines()!r}")
        return printed, judge(case["expect"], answered(binary, root, case["entry"]))
    finally:
        shutil.rmtree(root, ignore_errors=True)
        shutil.rmtree(aside, ignore_errors=True)


def main():
    """Run every case and print one block each, then the tally."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", default="./target/release/muundo")
    args = parser.parse_args()
    tally = {"right": 0, "abstained": 0, "WRONG": 0}
    failed = 0
    for case in CASES:
        print(f"=== {case['name']}")
        try:
            printed, verdicts = run_case(case, args.bin)
        except (OSError, subprocess.SubprocessError, ValueError) as error:
            failed += 1
            print(f"    FAILED: {error}")
            continue
        print("    it printed: " + " | ".join(printed.split()) if printed.strip() else "    (no output)")
        for line, verdict, detail in verdicts:
            tally[verdict] += 1
            print(f"    line {line:3d}  {verdict:10s} {detail}")
    print(f"\nright {tally['right']}   abstained {tally['abstained']}   WRONG {tally['WRONG']}")
    print(f"failed executions or traces: {failed}")
    return 1 if failed or tally["WRONG"] else 0


if __name__ == "__main__":
    sys.exit(main())
