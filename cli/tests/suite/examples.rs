//! `docs/EXAMPLES.md`, run. The test reads the page itself — its commands and
//! the answers it shows — runs each command, and compares, so the page cannot
//! go on promising what a command stopped doing, and cannot be edited into a
//! promise no command makes.
//!
//! How the page is read:
//!
//! - a recipe is a `## N. title` section; its ```` ```sh ```` fences are run
//!   line by line (`muundo …` with an optional `NAME=value` prefix and an
//!   optional `> file`, `jq [-c|-e] 'filter' file`, `echo $?   # N`), and a
//!   ```` ```json ```` or ```` ```text ```` fence after them is the answer they
//!   give;
//! - `<!-- after: echo "line" >> path -->`, invisible on the site, is an edit
//!   the page describes in prose: the test makes it on a copy of the tree and
//!   runs the recipe's last command again;
//! - a paragraph that opens with ``Exit `N` `` right after an answer is the
//!   exit code of the command that gave it; `echo $?   # N` is the exit code of
//!   the command above it; every other command must exit `0`.
//!
//! What is compared:
//!
//! - recipes 1, 2, 4 and 5 run on `examples/shop/`, whose answers do not
//!   change: the answer shown is the `jq` cut when the fence has one, else the
//!   `data` of the envelope, and every field and value it shows must be in the
//!   real answer. A field the page leaves out is not compared; an array is
//!   compared whole. A value that ends in `…` is elided — a hash or an id the
//!   page abbreviates — and only its presence is checked. A text answer is
//!   compared line by line and word by word, under the same rule for a word
//!   that ends in `…`.
//! - recipe 3 reads muundo's own `core/`, whose answer changes with every
//!   commit: only its form is compared — as many entries as `--top-n` asks,
//!   the keys the page shows with the same JSON types, scores in descending
//!   order from the floor the page states, and reasons that name a term the
//!   page lists, with a value past the threshold it gives that term.
//! - recipe 6 is a CI job run on `.`: its `run:` steps are run with the shop
//!   standing in for `.`, and must exit `0`, with the `jq -e` step's field
//!   present, of the type it is compared to, and true.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_muundo");

/// The mark of an elided value on the page.
const ELIDED: char = '\u{2026}';

/// The recipes whose answers are compared value for value.
const ON_THE_SHOP: [u32; 4] = [1, 2, 4, 5];
/// The recipe on muundo's own code, compared by its form.
const HOTSPOTS: u32 = 3;
/// The CI job.
const CI: u32 = 6;

/// The repository.
fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

/// A throwaway directory that belongs to exactly this call.
fn scratch(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-cli-examples-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

// ---------------------------------------------------------------- the page

enum Part {
    /// A fenced block: its language and its body.
    Fence(String, String),
    /// `<!-- after: … -->`: an edit the prose describes.
    After(String),
    /// A line of prose.
    Prose(String),
}

struct Recipe {
    number: u32,
    title: String,
    parts: Vec<Part>,
}

impl Recipe {
    /// The body of the one fence of this language.
    fn fence(&self, lang: &str) -> &str {
        let mut found = self.parts.iter().filter_map(|p| match p {
            Part::Fence(l, body) if l == lang => Some(body.as_str()),
            _ => None,
        });
        let body = found
            .next()
            .unwrap_or_else(|| panic!("{}: no ```{lang} fence", self.name()));
        assert!(
            found.next().is_none(),
            "{}: more than one ```{lang} fence",
            self.name()
        );
        body
    }

    /// The prose, joined so a phrase cut by a line break reads whole.
    fn prose(&self) -> String {
        let lines: Vec<&str> = self
            .parts
            .iter()
            .filter_map(|p| match p {
                Part::Prose(line) => Some(line.as_str()),
                _ => None,
            })
            .collect();
        lines.join(" ")
    }

    fn name(&self) -> String {
        format!("recipe {} ({})", self.number, self.title)
    }
}

/// `docs/EXAMPLES.md`, cut into its recipes.
fn recipes() -> Vec<Recipe> {
    let page = std::fs::read_to_string(repo().join("docs/EXAMPLES.md")).expect("docs/EXAMPLES.md");
    let mut recipes: Vec<Recipe> = Vec::new();
    let mut fence: Option<(String, Vec<&str>)> = None;
    for line in page.lines() {
        if let Some((lang, body)) = fence.as_mut() {
            if line.starts_with("```") {
                let part = Part::Fence(std::mem::take(lang), body.join("\n"));
                recipes
                    .last_mut()
                    .expect("a fence before the first recipe")
                    .parts
                    .push(part);
                fence = None;
            } else {
                body.push(line);
            }
            continue;
        }
        if let Some(heading) = line.strip_prefix("## ") {
            let (number, title) = heading
                .split_once(". ")
                .unwrap_or_else(|| panic!("a recipe heading is `## N. title`: {line}"));
            recipes.push(Recipe {
                number: number
                    .parse()
                    .unwrap_or_else(|_| panic!("a recipe heading is `## N. title`: {line}")),
                title: title.to_string(),
                parts: Vec::new(),
            });
            continue;
        }
        let Some(recipe) = recipes.last_mut() else {
            continue; // the introduction
        };
        if let Some(lang) = line.strip_prefix("```") {
            fence = Some((lang.trim().to_string(), Vec::new()));
        } else if let Some(edit) = line.trim().strip_prefix("<!-- after:") {
            let edit = edit
                .strip_suffix("-->")
                .unwrap_or_else(|| panic!("`<!-- after: … -->` on one line: {line}"));
            recipe.parts.push(Part::After(edit.trim().to_string()));
        } else if !line.trim().is_empty() {
            recipe.parts.push(Part::Prose(line.to_string()));
        }
    }
    assert!(fence.is_none(), "docs/EXAMPLES.md ends inside a fence");
    recipes
}

fn recipe(number: u32) -> Recipe {
    recipes()
        .into_iter()
        .find(|r| r.number == number)
        .unwrap_or_else(|| panic!("docs/EXAMPLES.md has no recipe {number}"))
}

/// A line of shell, cut into words; the `# comment` apart.
fn words(line: &str) -> (Vec<String>, Option<String>) {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' => {
                in_word = true;
                for d in chars.by_ref() {
                    if d == c {
                        break;
                    }
                    word.push(d);
                }
            }
            '#' if !in_word => {
                return (words, Some(chars.as_str().trim().to_string()));
            }
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            c => {
                word.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(word);
    }
    (words, None)
}

/// The exit code the paragraph right after an answer states, if it does.
fn stated_exit(after: &[Part]) -> Option<i32> {
    match after.first() {
        Some(Part::Prose(line)) => {
            let rest = line.strip_prefix("Exit `")?;
            let (code, _) = rest.split_once('`')?;
            Some(code.parse().expect("``Exit `N` `` names a number"))
        }
        _ => None,
    }
}

// --------------------------------------------------------------- the shell

/// What one `muundo` line did.
struct Ran {
    line: String,
    code: i32,
    stdout: String,
    /// What `echo $?   # N` says it must be.
    expected: Option<i32>,
}

/// What a fence of commands did.
struct Block {
    runs: Vec<Ran>,
    /// What its `jq` line printed, when it has one.
    jq: Option<Value>,
}

impl Block {
    fn last(&self) -> &Ran {
        self.runs.last().expect("a fence that runs muundo")
    }

    /// The answer the page cuts: the `jq` output, else the envelope's `data`.
    fn answer(&self) -> Value {
        if let Some(jq) = &self.jq {
            return jq.clone();
        }
        let last = self.last();
        let envelope: Value = serde_json::from_str(&last.stdout)
            .unwrap_or_else(|e| panic!("`{}` answered no JSON ({e}): {}", last.line, last.stdout));
        envelope["data"].clone()
    }

    /// Every command exits as the page says: the last one as `last` says,
    /// one under `echo $?` as its comment says, every other with `0`.
    fn check_exits(&self, last: Option<i32>, recipe: &Recipe) {
        let n = self.runs.len();
        for (i, run) in self.runs.iter().enumerate() {
            let expected = run
                .expected
                .or(if i + 1 == n { last } else { None })
                .unwrap_or(0);
            assert_eq!(
                run.code,
                expected,
                "{}: `{}` exited {}, the page says {expected}:\n{}",
                recipe.name(),
                run.line,
                run.code,
                run.stdout
            );
        }
    }
}

/// Runs the page's lines in a directory of their own, each `--root` pointed
/// at the repository's tree of that name unless the test moved it.
struct Shell {
    cwd: PathBuf,
    roots: BTreeMap<String, PathBuf>,
    edits: u32,
}

impl Shell {
    fn new(tag: &str) -> Shell {
        Shell {
            cwd: scratch(tag),
            roots: BTreeMap::new(),
            edits: 0,
        }
    }

    fn root(&self, name: &str) -> PathBuf {
        self.roots
            .get(name)
            .cloned()
            .unwrap_or_else(|| repo().join(name))
    }

    fn run(&self, lines: &str) -> Block {
        let mut block = Block {
            runs: Vec::new(),
            jq: None,
        };
        for line in lines.lines() {
            let (words, comment) = words(line);
            let mut rest = &words[..];
            let mut env = Vec::new();
            while let Some((first, tail)) = rest.split_first() {
                match first.split_once('=') {
                    Some((name, value))
                        if !name.is_empty()
                            && name.chars().all(|c| c.is_ascii_uppercase() || c == '_') =>
                    {
                        env.push((name.to_string(), value.to_string()));
                        rest = tail;
                    }
                    _ => break,
                }
            }
            match rest.first().map(String::as_str) {
                None => {}
                Some("muundo") => block.runs.push(self.muundo(line, &rest[1..], &env)),
                Some("jq") => block.jq = Some(self.jq(line, &rest[1..])),
                Some("echo") if rest[1..] == ["$?"] => {
                    let code = comment
                        .and_then(|c| c.parse().ok())
                        .unwrap_or_else(|| panic!("`echo $?` says the code: {line}"));
                    block
                        .runs
                        .last_mut()
                        .unwrap_or_else(|| panic!("`echo $?` after a command: {line}"))
                        .expected = Some(code);
                }
                Some(_) => panic!("a line of docs/EXAMPLES.md this test cannot run: {line}"),
            }
        }
        block
    }

    fn muundo(&self, line: &str, args: &[String], env: &[(String, String)]) -> Ran {
        let mut argv: Vec<OsString> = Vec::new();
        let mut into = None;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                ">" => into = args.next().cloned(),
                "--root" => {
                    let name = args.next().expect("--root names a tree");
                    argv.push(arg.into());
                    argv.push(self.root(name).into());
                }
                _ => argv.push(arg.into()),
            }
        }
        let out = Command::new(BIN)
            .args(&argv)
            .current_dir(&self.cwd)
            .env("MUUNDO_SNAPSHOT_DIR", self.cwd.join(".snapshots"))
            .env("MUUNDO_PARSE_CACHE_DIR", self.cwd.join(".parse-cache"))
            .envs(env.iter().map(|(k, v)| (k, v)))
            .output()
            .expect("run muundo");
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        if let Some(file) = into {
            std::fs::write(self.cwd.join(file), &stdout).expect("write the redirect");
        }
        Ran {
            line: line.trim().to_string(),
            code: out.status.code().unwrap_or(-1),
            stdout,
            expected: None,
        }
    }

    /// `jq [-c|-e] 'filter' file`, for a filter that is a path, or a path
    /// `==` a JSON literal.
    fn jq(&self, line: &str, args: &[String]) -> Value {
        let check = args.iter().any(|a| a == "-e");
        let rest: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
        let [filter, file] = rest[..] else {
            panic!("`jq [flags] 'filter' file`: {line}")
        };
        let text = std::fs::read_to_string(self.cwd.join(file))
            .unwrap_or_else(|e| panic!("`{line}`: {file}: {e}"));
        let doc: Value = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("`{line}`: {file} is not JSON ({e}): {text}"));
        let value = match filter.split_once(" == ") {
            None => select(&doc, filter).clone(),
            Some((path, literal)) => {
                let field = select(&doc, path);
                let literal: Value = serde_json::from_str(literal)
                    .unwrap_or_else(|e| panic!("`{line}`: {literal} is not JSON ({e})"));
                assert_eq!(
                    kind(field),
                    kind(&literal),
                    "`{line}`: {path} is {field}, not a {}",
                    kind(&literal)
                );
                Value::Bool(*field == literal)
            }
        };
        if check {
            assert!(
                !matches!(value, Value::Null | Value::Bool(false)),
                "`{line}` fails: {value}"
            );
        }
        value
    }

    /// `echo "line" >> path`, made on a copy of the tree that holds `path`;
    /// the copy then stands in for that tree.
    fn edit(&mut self, edit: &str) {
        let (words, _) = words(edit);
        let [echo, text, append, path] = &words[..] else {
            panic!("`<!-- after: echo \"line\" >> path -->`: {edit}")
        };
        assert!(
            echo == "echo" && append == ">>",
            "`<!-- after: echo \"line\" >> path -->`: {edit}"
        );
        let path = Path::new(path);
        let tree = path.parent().expect("a file in a tree");
        let file = path.file_name().expect("a file");
        let name = tree.to_str().expect("a UTF-8 path").to_string();
        self.edits += 1;
        let copy = self.cwd.join(format!("edited-{}", self.edits));
        copy_tree(&self.root(&name), &copy);
        let mut body = std::fs::read_to_string(copy.join(file)).expect("the edited file");
        body.push_str(text);
        body.push('\n');
        std::fs::write(copy.join(file), body).expect("edit");
        self.roots.insert(name, copy);
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.cwd);
    }
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("dir");
    for entry in std::fs::read_dir(from).expect("read the tree") {
        let entry = entry.expect("entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("type").is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).expect("copy");
        }
    }
}

/// A `.a.b.c` path, `null` where it leads nowhere — as `jq` answers.
fn select<'a>(doc: &'a Value, path: &str) -> &'a Value {
    let path = path.trim().strip_prefix('.').unwrap_or(path);
    path.split('.')
        .filter(|k| !k.is_empty())
        .fold(doc, |v, k| v.get(k).unwrap_or(&Value::Null))
}

fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

// --------------------------------------------------------------- comparing

/// Where the shown answer says what the real one does not.
fn differences(shown: &Value, real: &Value, at: &str, out: &mut Vec<String>) {
    match shown {
        Value::String(s) if s.ends_with(ELIDED) => {
            if !real.as_str().is_some_and(|r| !r.is_empty()) {
                out.push(format!("{at}: elided `{s}`, the real answer has {real}"));
            }
        }
        Value::Object(fields) => {
            for (key, value) in fields {
                match real.get(key) {
                    Some(r) => differences(value, r, &format!("{at}.{key}"), out),
                    None => out.push(format!("{at}.{key}: shown, absent from the real answer")),
                }
            }
        }
        Value::Array(items) => match real.as_array() {
            Some(r) if r.len() == items.len() => {
                for (i, (s, r)) in items.iter().zip(r).enumerate() {
                    differences(s, r, &format!("{at}[{i}]"), out);
                }
            }
            _ => out.push(format!("{at}: shown {shown}, the real answer has {real}")),
        },
        Value::Number(n) if real.as_f64() == n.as_f64() => {}
        _ if shown == real => {}
        _ => out.push(format!("{at}: shown {shown}, the real answer has {real}")),
    }
}

/// The same for a text answer: line by line, word by word.
fn text_differences(shown: &str, real: &str) -> Vec<String> {
    let shown: Vec<&str> = shown.lines().collect();
    let real: Vec<&str> = real.lines().collect();
    let mut out = Vec::new();
    if shown.len() != real.len() {
        out.push(format!(
            "{} lines shown, {} in the real answer",
            shown.len(),
            real.len()
        ));
    }
    for (i, (s, r)) in shown.iter().zip(&real).enumerate() {
        let sw: Vec<&str> = s.split(' ').collect();
        let rw: Vec<&str> = r.split(' ').collect();
        let same = sw.len() == rw.len()
            && sw
                .iter()
                .zip(&rw)
                .all(|(s, r)| s == r || (s.ends_with(ELIDED) && !r.is_empty()));
        if !same {
            out.push(format!(
                "line {}: shown `{s}`, the real answer has `{r}`",
                i + 1
            ));
        }
    }
    out
}

// ------------------------------------------------------------------- tests

/// A recipe added to the page, or one taken away, is a recipe this file must
/// learn to run.
#[test]
fn every_recipe_on_the_page_is_run_here() {
    let numbers: Vec<u32> = recipes().iter().map(|r| r.number).collect();
    let mut known: Vec<u32> = ON_THE_SHOP.to_vec();
    known.extend([HOTSPOTS, CI]);
    known.sort_unstable();
    assert_eq!(
        numbers, known,
        "docs/EXAMPLES.md's recipes are not the ones cli/tests/suite/examples.rs runs"
    );
}

/// Recipes 1, 2, 4 and 5, in the order of the page, in one directory: the
/// second verifies the report the first wrote, as a reader would.
#[test]
fn the_shop_recipes_answer_what_the_page_shows() {
    let mut shell = Shell::new("shop");
    for recipe in recipes().iter().filter(|r| ON_THE_SHOP.contains(&r.number)) {
        shell.roots.clear();
        let mut commands: Option<&str> = None;
        let mut block: Option<Block> = None;
        let mut answers = 0;
        for (i, part) in recipe.parts.iter().enumerate() {
            match part {
                Part::Prose(_) => {}
                Part::Fence(lang, body) if lang == "sh" => {
                    block = Some(shell.run(body));
                    commands = Some(body.as_str());
                }
                Part::After(edit) => {
                    shell.edit(edit);
                    let body = commands
                        .unwrap_or_else(|| panic!("{}: an edit before any command", recipe.name()));
                    block = Some(shell.run(body));
                }
                Part::Fence(lang, shown) if lang == "json" || lang == "text" => {
                    let block = block
                        .take()
                        .unwrap_or_else(|| panic!("{}: an answer with no command", recipe.name()));
                    block.check_exits(stated_exit(&recipe.parts[i + 1..]), recipe);
                    let (found, real) = if lang == "json" {
                        let shown: Value = serde_json::from_str(shown).unwrap_or_else(|e| {
                            panic!("{}: the page's JSON does not parse ({e})", recipe.name())
                        });
                        let real = block.answer();
                        let mut found = Vec::new();
                        differences(&shown, &real, "", &mut found);
                        (
                            found,
                            serde_json::to_string_pretty(&real).unwrap_or_default(),
                        )
                    } else {
                        let real = block.last().stdout.clone();
                        (text_differences(shown, &real), real)
                    };
                    assert!(
                        found.is_empty(),
                        "{}: the page shows what the command does not answer:\n  {}\nthe real answer:\n{real}",
                        recipe.name(),
                        found.join("\n  "),
                    );
                    answers += 1;
                }
                Part::Fence(lang, _) => {
                    panic!("{}: a ```{lang} fence this test cannot read", recipe.name())
                }
            }
        }
        assert!(answers > 0, "{}: shows no answer to check", recipe.name());
    }
}

/// Recipe 3 reads muundo's own `core/`: its values move with every commit,
/// its form does not.
#[test]
fn the_hotspots_recipe_has_the_form_the_page_shows() {
    let recipe = recipe(HOTSPOTS);
    let commands = recipe.fence("sh");
    let shown: Value = serde_json::from_str(recipe.fence("json"))
        .unwrap_or_else(|e| panic!("{}: the page's JSON does not parse ({e})", recipe.name()));
    let (args, _) = words(commands);
    let top_n: usize = args
        .iter()
        .position(|a| a == "--top-n")
        .and_then(|i| args.get(i + 1))
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("{}: the command names no --top-n", recipe.name()));

    // What the prose promises of every entry.
    let prose = recipe.prose();
    let floor: f64 = prose
        .split_once("listed from `")
        .and_then(|(_, rest)| rest.split_once('`'))
        .and_then(|(n, _)| n.parse().ok())
        .unwrap_or_else(|| {
            panic!(
                "{}: the page no longer says where scores start",
                recipe.name()
            )
        });
    let threshold = |term: &str| -> u64 {
        prose
            .split_once(&format!("{term} above "))
            .and_then(|(_, rest)| {
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                digits.parse().ok()
            })
            .unwrap_or_else(|| panic!("{}: the page gives no threshold for {term}", recipe.name()))
    };
    // Each reason, and the term of the page it reports.
    let vocabulary = [
        ("high fan-out", "fan-out"),
        ("high cyclomatic complexity", "complexity"),
        ("deep call depth", "depth"),
    ];

    let shape = shown
        .as_array()
        .and_then(|a| a.first())
        .and_then(Value::as_object)
        .unwrap_or_else(|| panic!("{}: the page shows no entry", recipe.name()));
    // The page first — a wrong page fails before the long run on core/.
    let check = |whose: &str, answer: &Value| {
        let entries = answer
            .as_array()
            .unwrap_or_else(|| panic!("{whose}: not a list: {answer}"));
        assert_eq!(
            entries.len(),
            top_n,
            "{whose}: {} entries for --top-n {top_n}",
            entries.len()
        );
        let mut previous = f64::INFINITY;
        for entry in entries {
            let fields = entry
                .as_object()
                .unwrap_or_else(|| panic!("{whose}: an entry is not an object: {entry}"));
            if whose == "the page" {
                let keys: Vec<&String> = fields.keys().collect();
                let expected: Vec<&String> = shape.keys().collect();
                assert_eq!(keys, expected, "the page's entries differ in their keys");
            }
            for (key, value) in shape {
                let got = fields.get(key).unwrap_or(&Value::Null);
                assert_eq!(
                    kind(got),
                    kind(value),
                    "{whose}: `{key}` is {got}, the page shows a {}",
                    kind(value)
                );
            }
            let score = entry["score"].as_f64().expect("a score");
            assert!(
                score >= floor && score <= previous,
                "{whose}: score {score} out of order, or under {floor}"
            );
            previous = score;
            let entity = entry["entity"].as_str().expect("an entity");
            let (file, _) = entity
                .split_once("::")
                .unwrap_or_else(|| panic!("{whose}: `{entity}` is not `file::name`"));
            if whose == "the real answer" {
                assert!(
                    repo().join("core").join(file).is_file(),
                    "{whose}: `{entity}` names no file of core/"
                );
            }
            for reason in entry["reasons"].as_array().expect("reasons") {
                let reason = reason.as_str().expect("a reason is a string");
                let parsed = reason
                    .strip_suffix(')')
                    .and_then(|r| r.split_once(" ("))
                    .and_then(|(name, n)| Some((name, n.parse::<u64>().ok()?)));
                let term = parsed.and_then(|(name, value)| {
                    let (_, term) = vocabulary.iter().find(|(n, _)| *n == name)?;
                    Some((*term, value))
                });
                let Some((term, value)) = term else {
                    panic!("{whose}: `{reason}` is not a reason the page documents");
                };
                assert!(
                    value > threshold(term),
                    "{whose}: `{reason}` is under the page's threshold for {term}"
                );
            }
        }
    };
    check("the page", &shown);

    let shell = Shell::new("hotspots");
    let block = shell.run(commands);
    block.check_exits(None, &recipe);
    check("the real answer", &block.answer());
}

/// Recipe 6 is a CI job on `.`; its steps run here on the shop.
#[test]
fn the_ci_recipe_runs_its_steps() {
    let recipe = recipe(CI);
    let steps: Vec<&str> = recipe
        .fence("yaml")
        .lines()
        .filter_map(|l| l.trim().strip_prefix("- run: "))
        .collect();
    assert!(!steps.is_empty(), "{}: no `run:` step", recipe.name());
    let mut shell = Shell::new("ci");
    shell
        .roots
        .insert(".".to_string(), repo().join("examples/shop"));
    let block = shell.run(&steps.join("\n"));
    block.check_exits(None, &recipe);
    assert!(
        block.jq.is_some(),
        "{}: the job no longer reads the state",
        recipe.name()
    );
    assert_eq!(
        block.answer(),
        Value::Bool(true),
        "{}: the state the job reads",
        recipe.name()
    );
    let verdict: Value = serde_json::from_str(&block.last().stdout).expect("verify answers JSON");
    assert_eq!(
        verdict["data"]["verified"],
        true,
        "{}: {verdict}",
        recipe.name()
    );
}
