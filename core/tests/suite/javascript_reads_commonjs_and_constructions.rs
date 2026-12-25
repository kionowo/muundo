//! JavaScript the way koa and commander.js write it — each case a call muundo
//! missed, or sent out of the tree, against the TypeScript checker.
//!
//! `module.exports = class Application` is what a `require` of the file
//! builds, and `module.exports = (…) => {…}` what it calls; `const proto =
//! module.exports = {…}` publishes its methods. `require('..')` of a package
//! directory loads its `package.json` `main`. `const app = new Koa()` types
//! `app`, through the import that names `Koa`, and `new commander.Command()`
//! through a namespace import. `'./index.js'` beside `index.d.ts` alone is the
//! declaration file. An ArkTS class reaches its own methods through `this`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tree of files, analysed: `(file, line, callee, resolution)` per edge.
fn answers(files: &[(&str, &str)]) -> Vec<(String, u32, String, String)> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "muundo-js-commonjs-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    for (path, body) in files {
        let at = Path::new(&dir).join(path);
        std::fs::create_dir_all(at.parent().expect("a parent")).expect("dir");
        std::fs::write(at, body).expect("write");
    }
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir,
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
    .call_edges
    .iter()
    .map(|e| {
        (
            e.file_path.clone(),
            e.line_number,
            e.callee.clone(),
            format!("{:?}", e.resolution),
        )
    })
    .collect()
}

/// The answers on one line of one file.
fn on(found: &[(String, u32, String, String)], file: &str, line: u32) -> Vec<String> {
    let mut named: Vec<String> = found
        .iter()
        .filter(|(f, l, _, _)| f == file && *l == line)
        .map(|(_, _, c, r)| format!("{c} [{r}]"))
        .collect();
    named.sort();
    named
}

const KOA: &[(&str, &str)] = &[
    ("package.json", "{ \"name\": \"koa\", \"main\": \"lib/application.js\" }\n"),
    (
        "lib/application.js",
        "const context = require('./context')\nmodule.exports = class Application {\n  use (fn) { return this }\n  handle () { return context.get() }\n}\n",
    ),
    (
        "lib/context.js",
        "const proto = module.exports = {\n  get () { return 1 }\n}\nif (Symbol.for) {\n  module.exports[Symbol.for('x')] = module.exports.get\n}\n",
    ),
    (
        "test-helpers/context.js",
        "module.exports = (req, res) => {\n  return req\n}\n",
    ),
    (
        "__tests__/application/app.test.js",
        "const Koa = require('../..')\nconst context = require('../../test-helpers/context')\nconst app = new Koa()\napp.use(() => {})\ncontext()\n",
    ),
];

/// `require('../..')` is the package's `main`; `new Koa()` builds the class
/// that file exports, and `app.use` is its member; `context()` calls the arrow
/// a file exports; `context.get()` the method an exported object holds.
#[test]
fn a_required_module_hands_back_what_it_exports() {
    let found = answers(KOA);
    assert_eq!(
        on(&found, "__tests__/application/app.test.js", 3),
        vec!["lib/application.js::Application [Some(InTree)]".to_string()]
    );
    assert_eq!(
        on(&found, "__tests__/application/app.test.js", 4),
        vec!["lib/application.js::Application::use [Some(InTree)]".to_string()]
    );
    assert_eq!(
        on(&found, "__tests__/application/app.test.js", 5),
        vec!["test-helpers/context.js::module::exports [Some(InTree)]".to_string()]
    );
    assert_eq!(
        on(&found, "lib/application.js", 4),
        vec!["lib/context.js::get [Some(InTree)]".to_string()]
    );
}

const COMMANDER: &[(&str, &str)] = &[
    ("lib/command.js", "export class Command {\n  command (name) { return this }\n}\n"),
    ("index.js", "import { Command } from './lib/command.js';\nexport { Command };\n"),
    ("typings/index.d.ts", "export class Command {\n  command(name: string): this;\n}\n"),
    (
        "tests/chain.test.js",
        "import * as commander from '../index.js';\nconst program = new commander.Command();\nprogram.command('sub');\n",
    ),
    (
        "typings/index.test-d.ts",
        "import * as commander from './index.js';\nconst program = new commander.Command();\nprogram.command('sub');\n",
    ),
    ("local.js", "class Local { run () {} }\nconst l = new Local()\nl.run()\n"),
];

/// `new commander.Command()` is the `Command` the imported module publishes:
/// the code for a test importing `'../index.js'`, the declaration file for a
/// file whose `'./index.js'` is `index.d.ts`. A value `new` built in a `.js`
/// file has the type it was built as.
#[test]
fn a_construction_types_the_value_through_the_import() {
    let found = answers(COMMANDER);
    assert_eq!(
        on(&found, "tests/chain.test.js", 3),
        vec!["lib/command.js::Command::command [Some(InTree)]".to_string()]
    );
    assert_eq!(
        on(&found, "typings/index.test-d.ts", 3),
        vec!["typings/index.d.ts::Command::command [Some(InTree)]".to_string()]
    );
    assert_eq!(
        on(&found, "local.js", 3),
        vec!["local.js::Local::run [Some(InTree)]".to_string()]
    );
}

/// ArkTS is TypeScript with ArkUI on top: `this.getArray(…)` in a HarmonyOS
/// class is the class's own method.
#[test]
fn an_arkts_class_calls_its_own_method() {
    let found = answers(&[(
        "entry/Presenter.ets",
        "export default class Presenter {\n  refresh() {\n    this.getArray([]);\n  }\n  getArray(data: string[]): string[] {\n    return data;\n  }\n}\n",
    )]);
    assert_eq!(
        on(&found, "entry/Presenter.ets", 3),
        vec!["entry/Presenter.ets::Presenter::getArray [Some(InTree)]".to_string()]
    );
}

const SETTINGS: &[(&str, &str)] = &[
    (
        "menu/Menu.ets",
        "export abstract class RootMenu {\n  abstract addController(key: string): void;\n}\nexport class BaseMenu {\n  getRoot(): RootMenu | null { return null }\n  run() {\n    this.getRoot()?.addController('k');\n  }\n}\nexport class MenuGroup extends BaseMenu {\n  sort(): void {}\n  each(menu: BaseMenu) {\n    if (menu instanceof MenuGroup) {\n      menu.sort();\n    }\n  }\n}\n",
    ),
    (
        "menu/Controllers.ets",
        "export class Base {\n  constructor(m: string) {}\n}\nexport class Mid extends Base {\n}\n@Observed\nexport class Leaf extends Mid {\n  constructor(m: string) {\n    super(m);\n  }\n  static make(): Leaf { return new Leaf('x') }\n}\n",
    ),
    (
        "model/Model.ets",
        "class Model {\n  getAll(): number { return 1 }\n}\nexport default new Model();\n",
    ),
    ("entry/Use.ets", "import Model from '../model/Model';\nexport function use(): number {\n  return Model.getAll();\n}\n"),
];

/// What the TypeScript checker names in a HarmonyOS tree: an abstract
/// method; the member a `RootMenu | null` result has; the class a value is
/// narrowed to by `instanceof`; the constructor an ancestor declares, for a
/// `super(…)` through a base that writes none; a decorated class from its
/// decorator; the class a module exports one instance of.
#[test]
fn arkts_reads_what_the_checker_names() {
    let found = answers(SETTINGS);
    assert_eq!(
        on(&found, "menu/Menu.ets", 7).first().cloned(),
        Some("menu/Menu.ets::BaseMenu::getRoot [Some(InTree)]".to_string())
    );
    assert!(
        on(&found, "menu/Menu.ets", 7)
            .contains(&"menu/Menu.ets::RootMenu::addController [Some(InTree)]".to_string()),
        "{:?}",
        on(&found, "menu/Menu.ets", 7)
    );
    assert_eq!(
        on(&found, "menu/Menu.ets", 14),
        vec!["menu/Menu.ets::MenuGroup::sort [Some(InTree)]".to_string()]
    );
    assert_eq!(
        on(&found, "menu/Controllers.ets", 9),
        vec!["menu/Controllers.ets::Base::constructor [Some(InTree)]".to_string()]
    );
    assert_eq!(
        on(&found, "entry/Use.ets", 3),
        vec!["model/Model.ets::Model::getAll [Some(InTree)]".to_string()]
    );
}

const TOAST: &[(&str, &str)] = &[
    (
        "src/core/toast.ts",
        "const createHandler = (type: string) => (message: string) => message;\nconst toast = (message: string) => createHandler('blank')(message);\ntoast.error = createHandler('error');\ntoast.dismiss = (id?: string) => {};\nexport { toast };\n",
    ),
    ("src/index.ts", "import { toast } from './core/toast';\nexport default toast;\n"),
    ("test/toast.test.tsx", "import toast from '../src';\ntoast.error('x');\ntoast.dismiss('y');\n"),
];

/// `export default toast` of a name the index imports reaches the function
/// in `core/toast.ts`, and `toast.error = createHandler('error')` declares
/// what `toast.error(…)` runs.
#[test]
fn a_default_export_is_followed_to_its_declaration() {
    let found = answers(TOAST);
    assert_eq!(
        on(&found, "test/toast.test.tsx", 2),
        vec!["src/core/toast.ts::toast::error [Some(InTree)]".to_string()]
    );
    assert_eq!(
        on(&found, "test/toast.test.tsx", 3),
        vec!["src/core/toast.ts::toast::dismiss [Some(InTree)]".to_string()]
    );
}

const RESPONSE: &[(&str, &str)] = &[
    (
        "lib/response.js",
        "module.exports = {\n  set (field, val) { return field },\n  redirect (url) {\n    this.set('Location', url)\n  }\n}\n",
    ),
    (
        "test-helpers/context.js",
        "module.exports = (req) => req\nmodule.exports.request = (req) => module.exports(req)\n",
    ),
    ("test/length.test.js", "const request = require('../test-helpers/context').request\nrequest()\n"),
    (
        "lib/command.js",
        "class Command {\n  /**\n   * @return {Command} `this` command for chaining\n   */\n  option (flags) { return this }\n  parse () {}\n}\n/**\n * @returns Command\n */\nfunction createCommand () { return new Command() }\nconst program = createCommand()\nprogram.option('-a').parse()\nmodule.exports = { Command, createCommand }\n",
    ),
];

/// `this.set(…)` in a method of an exported object literal is that object's
/// `set`; `require('…').request` binds the property the module exports; a
/// JSDoc `@return {Command}` types what a call returns, through a chain.
#[test]
fn an_object_literal_a_required_property_and_jsdoc_types() {
    let found = answers(RESPONSE);
    assert_eq!(
        on(&found, "lib/response.js", 4),
        vec!["lib/response.js::set [Some(InTree)]".to_string()]
    );
    assert_eq!(
        on(&found, "test/length.test.js", 2),
        vec!["test-helpers/context.js::module::exports::request [Some(InTree)]".to_string()]
    );
    assert!(
        on(&found, "lib/command.js", 13)
            .contains(&"lib/command.js::Command::parse [Some(InTree)]".to_string()),
        "{:?}",
        on(&found, "lib/command.js", 13)
    );
}

const CHAINS: &[(&str, &str)] = &[
    ("package.json", "{ \"name\": \"commander\", \"main\": \"./index.js\", \"types\": \"typings/index.d.ts\" }\n"),
    ("index.js", "export class Command {\n  command (name) { return this }\n}\n"),
    (
        "typings/index.d.ts",
        "export class Command {\n  command(name: string): ReturnType<this['createCommand']>;\n  createCommand(name?: string): Command;\n  description(text: string): this;\n  option(flags: string): this;\n}\n",
    ),
    (
        "examples/chain.js",
        "import { Command } from 'commander';\nconst program = new Command();\nprogram\n  .command('sub')\n  .description('d')\n  .option('-a');\n",
    ),
    (
        "lib/help.js",
        "class Help {\n  /**\n   * @param {Help} helper\n   */\n  format (helper) {\n    return helper.pad()\n  }\n  pad () { return '' }\n}\nfunction makeHelp () {\n  const help = new Help()\n  return help\n}\nmakeHelp().pad()\nfunction make () { return 1 }\nmake()\nfunction make () { return 2 }\nmake()\n",
    ),
];

/// A chain written one call per line files each call on its own line; a
/// package importing itself by name reads its `types`; `this` and
/// `ReturnType<this[…]>` returned by a declaration keep the chain going; a
/// JSDoc `@param {Help}` types a parameter; a function returning the local it
/// built returns that class; of two functions of one name, the call reaches
/// the nearest one written above it.
#[test]
fn chains_jsdoc_and_a_package_naming_itself() {
    let found = answers(CHAINS);
    assert_eq!(
        on(&found, "examples/chain.js", 4),
        vec!["typings/index.d.ts::Command::command [Some(InTree)]".to_string()]
    );
    assert_eq!(
        on(&found, "examples/chain.js", 5),
        vec!["typings/index.d.ts::Command::description [Some(InTree)]".to_string()]
    );
    assert_eq!(
        on(&found, "examples/chain.js", 6),
        vec!["typings/index.d.ts::Command::option [Some(InTree)]".to_string()]
    );
    assert_eq!(
        on(&found, "lib/help.js", 6),
        vec!["lib/help.js::Help::pad [Some(InTree)]".to_string()]
    );
    assert!(
        on(&found, "lib/help.js", 14)
            .contains(&"lib/help.js::Help::pad [Some(InTree)]".to_string()),
        "{:?}",
        on(&found, "lib/help.js", 14)
    );
}
