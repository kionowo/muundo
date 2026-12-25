//! A PHP call is placed the way PHP itself resolves the names it writes.
//!
//! Measured against each project's own test run under Xdebug: PHP-Parser
//! went from 38.7 % to 82 % of its in-tree calls named right, Monolog to
//! 92 %, ramsey-uuid to 89 %. Each rule below is one of those steps, on a
//! project small enough to read in full.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use muundo_core::models::{AnalysisReport, CallResolution};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-php-names-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Write `files` under `dir`, making their directories.
fn write(dir: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).expect("dir");
        std::fs::write(path, text).expect("write");
    }
}

/// The analysis of `dir`.
fn analysed(dir: &Path) -> AnalysisReport {
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
}

/// What the call written on `line` of `file` whose callee ends in `tail` was
/// answered: the callee, and how it resolved.
fn answer<'r>(
    report: &'r AnalysisReport,
    file: &str,
    line: u32,
    tail: &str,
) -> (&'r str, Option<&'r CallResolution>) {
    report
        .call_edges
        .iter()
        .find(|e| e.file_path == file && e.line_number == line && e.callee.ends_with(tail))
        .map(|e| (e.callee.as_str(), e.resolution.as_ref()))
        .unwrap_or_else(|| {
            let here: Vec<_> = report
                .call_edges
                .iter()
                .filter(|e| e.file_path == file && e.line_number == line)
                .map(|e| e.callee.as_str())
                .collect();
            panic!("no call ending in {tail} at {file}:{line}; there: {here:?}")
        })
}

const IN_TREE: Option<&CallResolution> = Some(&CallResolution::InTree);
const OUTSIDE: Option<&CallResolution> = Some(&CallResolution::Outside);

/// The project: a library under `src/`, and a test under `tests/` that
/// extends PHPUnit's `TestCase`, which the tree does not hold.
fn a_project() -> PathBuf {
    let dir = scratch();
    write(
        &dir,
        &[
            (
                "src/Node.php",
                "<?php\nnamespace Acme;\ninterface Node { public function getType(): string; }\n",
            ),
            (
                "src/NodeAbstract.php",
                "<?php\nnamespace Acme;\n\
                 abstract class NodeAbstract implements Node {\n\
                 \x20   public function getLine(): int { return 1; }\n\
                 \x20   public function indentStacktraces(): static { return $this; }\n}\n",
            ),
            (
                "src/Node/Stmt/Echo_.php",
                "<?php\nnamespace Acme\\Node\\Stmt;\nuse Acme\\NodeAbstract;\n\
                 class Echo_ extends NodeAbstract {\n\
                 \x20   public function getType(): string { return 'Stmt_Echo'; }\n\
                 \x20   public static function make(): self { return new self(); }\n}\n",
            ),
            (
                "src/Helpers.php",
                "<?php\nnamespace Acme;\n\
                 final class Helpers {\n\
                 \x20   public static function norm($x) { return $x; }\n\
                 \x20   public static function first(): Node\\Stmt\\Echo_ { return new Node\\Stmt\\Echo_(); }\n\
                 \x20   public function dump($node) {\n\
                 \x20       if ($node instanceof Node) {\n\
                 \x20           return $node->getType();\n\
                 \x20       }\n\
                 \x20       return Helpers::norm($node);\n\
                 \x20   }\n}\n",
            ),
            (
                "tests/EchoTest.php",
                "<?php\nnamespace Acme\\Tests;\nuse Acme\\Node;\nuse Acme\\Helpers;\n\
                 use PHPUnit\\Framework\\TestCase;\n\
                 class EchoTest extends TestCase {\n\
                 \x20   protected function setUp(): void { parent::setUp(); }\n\
                 \x20   public function testIt(): void {\n\
                 \x20       $e = new Node\\Stmt\\Echo_();\n\
                 \x20       $this->assertSame('Stmt_Echo', $e->getType());\n\
                 \x20       $e->indentStackTraces();\n\
                 \x20       Helpers::first()->getLine();\n\
                 \x20       $f = Helpers::first();\n\
                 \x20       $f->getLine();\n\
                 \x20   }\n}\n",
            ),
        ],
    );
    dir
}

#[test]
fn a_qualified_or_namespaced_name_is_the_class_php_resolves_it_to() {
    let dir = a_project();
    let report = analysed(&dir);
    // `new Node\Stmt\Echo_()` under `use Acme\Node;`.
    assert_eq!(
        answer(&report, "tests/EchoTest.php", 9, "Echo_"),
        ("src/Node/Stmt/Echo_.php::Echo_", IN_TREE)
    );
    // `new self()` constructs the class it is written in.
    assert_eq!(
        answer(&report, "src/Node/Stmt/Echo_.php", 6, "Echo_"),
        ("src/Node/Stmt/Echo_.php::Echo_", IN_TREE)
    );
    // `Helpers::norm()` in the namespace `Acme`, with no `use` for it.
    assert_eq!(
        answer(&report, "src/Helpers.php", 10, "norm"),
        ("src/Helpers.php::Helpers::norm", IN_TREE)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_member_of_phpunit_leaves_the_tree_and_a_case_is_no_part_of_a_name() {
    let dir = a_project();
    let report = analysed(&dir);
    assert_eq!(
        answer(&report, "tests/EchoTest.php", 10, "assertSame").1,
        OUTSIDE
    );
    assert_eq!(answer(&report, "tests/EchoTest.php", 7, "setUp").1, OUTSIDE);
    // `indentStackTraces()` runs the `indentStacktraces` the tree declares.
    assert_eq!(
        answer(&report, "tests/EchoTest.php", 11, "Stacktraces"),
        (
            "src/NodeAbstract.php::NodeAbstract::indentStacktraces",
            IN_TREE
        )
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn instanceof_a_return_type_and_a_local_a_call_fills_type_the_receiver() {
    let dir = a_project();
    let report = analysed(&dir);
    assert_eq!(
        answer(&report, "src/Helpers.php", 8, "getType"),
        ("src/Node.php::Node::getType", IN_TREE)
    );
    // `Helpers::first()->getLine()`: what `first` returns, a chain on it.
    assert_eq!(
        answer(&report, "tests/EchoTest.php", 12, "getLine"),
        ("src/NodeAbstract.php::NodeAbstract::getLine", IN_TREE)
    );
    // `$f = Helpers::first(); $f->getLine();`
    assert_eq!(
        answer(&report, "tests/EchoTest.php", 14, "getLine"),
        ("src/NodeAbstract.php::NodeAbstract::getLine", IN_TREE)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_trait_reads_the_field_its_classes_declare() {
    let dir = scratch();
    write(
        &dir,
        &[
            (
                "src/Fields.php",
                "<?php\nnamespace R;\nclass Fields { public function getVersion(): int { return 4; } }\n",
            ),
            (
                "src/VersionTrait.php",
                "<?php\nnamespace R;\ntrait VersionTrait {\n\
                 \x20   public function version(): int { return $this->fields->getVersion(); }\n}\n",
            ),
            (
                "src/Uuid.php",
                "<?php\nnamespace R;\nclass Uuid { use VersionTrait; protected Fields $fields; }\n",
            ),
        ],
    );
    let report = analysed(&dir);
    assert_eq!(
        answer(&report, "src/VersionTrait.php", 4, "getVersion"),
        ("src/Fields.php::Fields::getVersion", IN_TREE)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_library_interface_the_tree_implements_proves_no_departure() {
    let dir = scratch();
    write(
        &dir,
        &[
            (
                "src/Logger.php",
                "<?php\nnamespace Mono;\nuse Psr\\Log\\LoggerInterface;\n\
                 class Logger implements LoggerInterface { public function log($m): void {} }\n",
            ),
            (
                "src/Factory.php",
                "<?php\nnamespace Mono;\nuse Psr\\Log\\LoggerInterface;\n\
                 class Factory {\n\
                 \x20   public function make(): LoggerInterface { return new Logger(); }\n\
                 \x20   public function go(): void { $l = $this->make(); $l->log('x'); }\n}\n",
            ),
        ],
    );
    let report = analysed(&dir);
    assert_ne!(answer(&report, "src/Factory.php", 6, "log").1, OUTSIDE);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn composer_json_decides_which_of_two_files_holds_a_class() {
    let dir = scratch();
    let class = "<?php\nnamespace Shop\\Store;\nclass Count { public static function of(): int { return 0; } }\n";
    write(
        &dir,
        &[
            ("composer.json", r#"{"autoload": {"psr-4": {"Shop\\": "src/"}}}"#),
            ("src/Store/Count.php", class),
            ("legacy/Store/Count.php", class),
            (
                "src/App.php",
                "<?php\nnamespace Shop;\nuse Shop\\Store\\Count;\nfunction main() { return Count::of(); }\n",
            ),
        ],
    );
    let report = analysed(&dir);
    assert_eq!(
        answer(&report, "src/App.php", 4, "of"),
        ("src/Store/Count.php::Count::of", IN_TREE)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn two_classes_of_one_name_answer_the_same_on_every_run() {
    let dir = scratch();
    write(
        &dir,
        &[
            (
                "src/Iface.php",
                "<?php\nnamespace R;\ninterface Iface { public function toString(): string; }\n",
            ),
            (
                "src/Base.php",
                "<?php\nnamespace R;\nclass Base implements Iface { public function toString(): string { return ''; } }\n",
            ),
            (
                "src/Nonstandard/V6.php",
                "<?php\nnamespace R\\Nonstandard;\nuse R\\Base;\nuse R\\Iface;\n\
                 class V6 extends Base implements Iface {\n\
                 \x20   public static function make(): self { return new self(); }\n}\n",
            ),
            (
                "src/Rfc/V6.php",
                "<?php\nnamespace R\\Rfc;\nuse R\\Nonstandard\\V6 as Old;\nuse R\\Iface;\n\
                 final class V6 extends Old implements Iface {}\n",
            ),
            (
                "tests/T.php",
                "<?php\nnamespace R\\Tests;\nuse R\\Nonstandard\\V6;\n\
                 function t() { $u = V6::make(); return $u->toString(); }\n",
            ),
        ],
    );
    let first = answer(&analysed(&dir), "tests/T.php", 4, "toString")
        .0
        .to_string();
    for _ in 0..8 {
        assert_eq!(
            answer(&analysed(&dir), "tests/T.php", 4, "toString").0,
            first
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_coalesce_of_one_class_and_an_assertion_type_the_value() {
    let dir = scratch();
    write(
        &dir,
        &[
            (
                "src/Deprecated.php",
                "<?php\nnamespace R;\ninterface Deprecated { public function getNumberConverter(): Converter; }\n",
            ),
            (
                "src/UuidInterface.php",
                "<?php\nnamespace R;\ninterface UuidInterface extends Deprecated { public function getFields(): Fields; }\n",
            ),
            (
                "src/Fields.php",
                "<?php\nnamespace R;\ninterface Fields { public function getBytes(): string; }\n",
            ),
            (
                "src/Rfc4122/Fields.php",
                "<?php\nnamespace R\\Rfc4122;\ninterface Fields extends \\R\\Fields { public function getNode(): string; }\n",
            ),
            (
                "src/Converter.php",
                "<?php\nnamespace R;\nclass Converter { public function fromHex(string $h): string { return $h; } }\n",
            ),
            (
                "src/Lazy.php",
                "<?php\nnamespace R;\n\
                 class Lazy {\n\
                 \x20   private ?UuidInterface $unwrapped = null;\n\
                 \x20   private ?Converter $converter = null;\n\
                 \x20   private function unwrap(): UuidInterface { return $this->unwrapped; }\n\
                 \x20   public function a(): Converter { return ($this->unwrapped ?? $this->unwrap())->getNumberConverter(); }\n\
                 \x20   public function b(): string {\n\
                 \x20       $instance = ($this->unwrapped ?? $this->unwrap());\n\
                 \x20       $fields = $instance->getFields();\n\
                 \x20       assert($fields instanceof \\R\\Rfc4122\\Fields);\n\
                 \x20       return $instance->getNumberConverter()->fromHex($fields->getNode());\n\
                 \x20   }\n\
                 \x20   public function c(): string { return ($this->converter ?? $this->unwrap())->fromHex(''); }\n}\n",
            ),
        ],
    );
    let report = analysed(&dir);
    // `?UuidInterface` and a method returning `UuidInterface`: either side is
    // a `UuidInterface`, whose parent interface declares the method.
    assert_eq!(
        answer(&report, "src/Lazy.php", 7, "getNumberConverter"),
        (
            "src/Deprecated.php::Deprecated::getNumberConverter",
            IN_TREE
        )
    );
    assert_eq!(
        answer(&report, "src/Lazy.php", 10, "getFields"),
        ("src/UuidInterface.php::UuidInterface::getFields", IN_TREE)
    );
    // After `assert($fields instanceof Rfc4122\Fields)`, `$fields` is one.
    assert_eq!(
        answer(&report, "src/Lazy.php", 12, "getNode"),
        ("src/Rfc4122/Fields.php::Fields::getNode", IN_TREE)
    );
    // A `Converter` on one side and a `UuidInterface` on the other: the
    // source does not say which, and the call is named nowhere.
    assert!(!report
        .call_edges
        .iter()
        .any(|e| e.file_path == "src/Lazy.php"
            && e.line_number == 14
            && e.callee.ends_with("fromHex")
            && e.resolution.as_ref() == IN_TREE));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_loop_over_a_literal_of_calls_holds_what_they_all_return() {
    let dir = scratch();
    write(
        &dir,
        &[
            (
                "src/UuidInterface.php",
                "<?php\nnamespace R;\ninterface UuidInterface { public function toString(): string; }\n",
            ),
            (
                "src/Other.php",
                "<?php\nnamespace R;\nclass Other { public function toString(): string { return ''; } }\n",
            ),
            (
                "src/Uuid.php",
                "<?php\nnamespace R;\n\
                 class Uuid implements UuidInterface {\n\
                 \x20   public static function fromString(string $s): UuidInterface { return new Uuid(); }\n\
                 \x20   public static function fromBytes(string $b): UuidInterface { return new Uuid(); }\n\
                 \x20   public static function other(): Other { return new Other(); }\n\
                 \x20   public function toString(): string { return ''; }\n}\n",
            ),
            (
                "tests/UuidTest.php",
                "<?php\nnamespace R;\n\
                 function same($s, $b) {\n\
                 \x20   $uuids = [\n\
                 \x20       Uuid::fromString($s),\n\
                 \x20       Uuid::fromBytes($b),\n\
                 \x20   ];\n\
                 \x20   foreach ($uuids as $uuid) {\n\
                 \x20       $uuid->toString();\n\
                 \x20   }\n\
                 }\n\
                 function mixed($s) {\n\
                 \x20   $uuids = [\n\
                 \x20       Uuid::fromString($s),\n\
                 \x20       Uuid::other(),\n\
                 \x20   ];\n\
                 \x20   foreach ($uuids as $uuid) {\n\
                 \x20       $uuid->toString();\n\
                 \x20   }\n\
                 }\n",
            ),
        ],
    );
    let report = analysed(&dir);
    assert_eq!(
        answer(&report, "tests/UuidTest.php", 9, "toString"),
        ("src/UuidInterface.php::UuidInterface::toString", IN_TREE)
    );
    // A `UuidInterface` and an `Other`: either may be the element.
    assert_ne!(
        answer(&report, "tests/UuidTest.php", 18, "toString").1,
        IN_TREE
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_loop_variable_the_body_reassigns_holds_no_element_of_the_literal() {
    let dir = scratch();
    write(
        &dir,
        &[
            (
                "src/Node.php",
                "<?php\nnamespace R;\nclass Node {\n\
                 \x20   public function leaf(): Leaf { return new Leaf(); }\n\
                 \x20   public function name(): string { return ''; }\n}\n",
            ),
            (
                "src/Leaf.php",
                "<?php\nnamespace R;\nclass Leaf { public function name(): string { return ''; } }\n",
            ),
            (
                "src/Factory.php",
                "<?php\nnamespace R;\nclass Factory { public static function node(): Node { return new Node(); } }\n",
            ),
            (
                "src/Walk.php",
                "<?php\nnamespace R;\n\
                 function walk() {\n\
                 \x20   $items = [Factory::node(), Factory::node()];\n\
                 \x20   foreach ($items as $it) {\n\
                 \x20       $it = $it->leaf();\n\
                 \x20       $it->name();\n\
                 \x20   }\n\
                 }\n",
            ),
        ],
    );
    let report = analysed(&dir);
    // After `$it = $it->leaf()`, `$it` is a `Leaf`, never the `Node` the
    // literal's elements are.
    assert!(!report
        .call_edges
        .iter()
        .any(|e| e.file_path == "src/Walk.php"
            && e.line_number == 7
            && e.callee == "src/Node.php::Node::name"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_trait_calls_the_method_the_interface_of_its_classes_declares() {
    let dir = scratch();
    write(
        &dir,
        &[
            (
                "src/FieldsInterface.php",
                "<?php\nnamespace R;\ninterface FieldsInterface { public function getBytes(): string; }\n",
            ),
            (
                "src/VariantTrait.php",
                "<?php\nnamespace R;\n\
                 trait VariantTrait {\n\
                 \x20   abstract public function getBytes(): string;\n\
                 \x20   public function getVariant(): int { return strlen($this->getBytes()); }\n\
                 \x20   public function isReserved(): bool { return $this->isMax(); }\n}\n",
            ),
            (
                "src/MaxTrait.php",
                "<?php\nnamespace R;\ntrait MaxTrait { public function isMax(): bool { return true; } }\n",
            ),
            (
                "src/Rfc4122/Fields.php",
                "<?php\nnamespace R\\Rfc4122;\nuse R\\FieldsInterface;\nuse R\\VariantTrait;\nuse R\\MaxTrait;\n\
                 final class Fields implements FieldsInterface {\n\
                 \x20   use MaxTrait;\n\
                 \x20   use VariantTrait;\n\
                 \x20   public function getBytes(): string { return ''; }\n}\n",
            ),
            (
                "src/Nonstandard/Fields.php",
                "<?php\nnamespace R\\Nonstandard;\nuse R\\FieldsInterface;\nuse R\\VariantTrait;\n\
                 final class Fields implements FieldsInterface {\n\
                 \x20   use VariantTrait;\n\
                 \x20   public function getBytes(): string { return ''; }\n\
                 \x20   public function isMax(): bool { return false; }\n}\n",
            ),
        ],
    );
    let report = analysed(&dir);
    // Each class declares its own `getBytes`, and both implement the
    // interface declaring it — not the trait's `abstract`, which never runs.
    assert_eq!(
        answer(&report, "src/VariantTrait.php", 5, "getBytes"),
        (
            "src/FieldsInterface.php::FieldsInterface::getBytes",
            IN_TREE
        )
    );
    // `MaxTrait`'s in one class, the class's own in the other, and no
    // interface declares it: the trait does not say which.
    assert_ne!(
        answer(&report, "src/VariantTrait.php", 6, "isMax").1,
        IN_TREE
    );
    // A CLASS THAT USES NO TRAIT changes its bases between two analyses
    // sharing one call store: the trait's call read only the classes of its
    // own trait, and is given again rather than resolved again.
    let unrelated = |base: &str| {
        format!(
            "<?php\nnamespace R;\nclass BaseA {{}}\nclass BaseB {{}}\nclass Other extends {base} {{}}\n"
        )
    };
    write(&dir, &[("src/Other.php", &unrelated("BaseA"))]);
    let cache_dir = scratch();
    let cache = muundo_core::ParseCache::open(&cache_dir).expect("a parse cache");
    let options = muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    };
    let cancel = muundo_core::CancellationToken::new();
    let analyse = || {
        muundo_core::analyze_with_parse_cache(&options, &cancel, Some(&cache))
            .expect("analysis succeeds")
    };
    analyse();
    write(&dir, &[("src/Other.php", &unrelated("BaseB"))]);
    let again = analyse();
    assert_eq!(
        answer(&again, "src/VariantTrait.php", 5, "getBytes").0,
        "src/FieldsInterface.php::FieldsInterface::getBytes"
    );
    let (given_again, resolved_again) =
        muundo_core::calls_answered_again(&dir).expect("the analysis kept its answers");
    assert!(given_again > 0, "nothing was given again");
    assert_eq!(resolved_again, 0, "a call was resolved again");
    let _ = std::fs::remove_dir_all(&cache_dir);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_closure_kept_in_an_array_takes_what_its_one_caller_passes() {
    let parser = |calls: &str| {
        let dir = scratch();
        write(
            &dir,
            &[
                (
                    "src/ParserAbstract.php",
                    &format!(
                        "<?php\nnamespace P;\n\
                         abstract class ParserAbstract {{\n\
                         \x20   protected array $reduceCallbacks;\n\
                         \x20   protected function getAttributes(int $pos): array {{ return []; }}\n\
                         \x20   public function doParse(int $rule, int $stackPos) {{\n\
                         \x20       $reduceCallbacks = $this->reduceCallbacks;\n\
                         \x20       $callback = $reduceCallbacks[$rule];\n\
                         {calls}\
                         \x20   }}\n}}\n"
                    ),
                ),
                (
                    "src/Php8.php",
                    "<?php\nnamespace P;\n\
                     class Php8 extends ParserAbstract {\n\
                     \x20   protected function initReduceCallbacks(): void {\n\
                     \x20       $this->reduceCallbacks = [\n\
                     \x20           0 => null,\n\
                     \x20           1 => static function ($self, $stackPos) {\n\
                     \x20               $self->getAttributes($stackPos);\n\
                     \x20           },\n\
                     \x20       ];\n\
                     \x20   }\n}\n",
                ),
            ],
        );
        dir
    };
    // `$callback($this, $stackPos)` is the one site calling the closures:
    // `$self` is the `ParserAbstract` it passes.
    let dir = parser("\x20       $callback($this, $stackPos);\n");
    assert_eq!(
        answer(&analysed(&dir), "src/Php8.php", 8, "getAttributes"),
        (
            "src/ParserAbstract.php::ParserAbstract::getAttributes",
            IN_TREE
        )
    );
    let _ = std::fs::remove_dir_all(&dir);
    // A second site may pass something else: `$self` stays unknown.
    let dir = parser(
        "\x20       $callback($this, $stackPos);\n\
         \x20       $other = $this->reduceCallbacks[0];\n\
         \x20       $other(null, $stackPos);\n",
    );
    assert_ne!(
        answer(&analysed(&dir), "src/Php8.php", 8, "getAttributes").1,
        IN_TREE
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parent_construct_is_the_base_the_class_extends_when_another_class_shares_its_name() {
    let dir = scratch();
    write(
        &dir,
        &[
            (
                "src/Uuid.php",
                "<?php\nnamespace R;\nclass Uuid { public function __construct(int $a) {} }\n",
            ),
            (
                "src/Nonstandard/Uuid.php",
                "<?php\nnamespace R\\Nonstandard;\nuse R\\Uuid as BaseUuid;\n\
                 class Uuid extends BaseUuid {\n\
                 \x20   public function __construct(int $a) { parent::__construct($a); }\n}\n",
            ),
            (
                "src/Rfc4122/UuidV1.php",
                "<?php\nnamespace R\\Rfc4122;\nuse R\\Uuid;\n\
                 final class UuidV1 extends Uuid {\n\
                 \x20   public function __construct(int $a) { parent::__construct($a); }\n\
                 \x20   public function make(): void { parent::build(); }\n}\n",
            ),
        ],
    );
    let report = analysed(&dir);
    assert_eq!(
        answer(&report, "src/Rfc4122/UuidV1.php", 5, "__construct"),
        ("src/Uuid.php::Uuid::__construct", IN_TREE)
    );
    assert_eq!(
        answer(&report, "src/Nonstandard/Uuid.php", 5, "__construct"),
        ("src/Uuid.php::Uuid::__construct", IN_TREE)
    );
    // No base declares `build`: the other `Uuid` is no answer either.
    assert_ne!(
        answer(&report, "src/Rfc4122/UuidV1.php", 6, "build").1,
        IN_TREE
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_private_property_built_once_holds_the_class_it_was_built_as() {
    let dir = scratch();
    let test = |name: &str, more: &str| {
        format!(
            "<?php\nnamespace R;\n\
             class {name} {{\n\
             \x20   private $codec;\n\
             \x20   protected function setUp(): void {{ $this->codec = new Codec(); }}\n\
             \x20   public function testIt(): void {{ $this->codec->encode(); }}\n\
             {more}}}\n"
        )
    };
    write(
        &dir,
        &[
            (
                "src/Codec.php",
                "<?php\nnamespace R;\nclass Codec { public function encode(): string { return ''; } }\n",
            ),
            (
                "src/Other.php",
                "<?php\nnamespace R;\nclass Other { public function encode(): string { return ''; } }\n",
            ),
            ("tests/OnceTest.php", &test("OnceTest", "")),
            (
                "tests/TwiceTest.php",
                &test(
                    "TwiceTest",
                    "\x20   public function other(): void { $this->codec = new Other(); }\n",
                ),
            ),
        ],
    );
    let report = analysed(&dir);
    assert_eq!(
        answer(&report, "tests/OnceTest.php", 6, "encode"),
        ("src/Codec.php::Codec::encode", IN_TREE)
    );
    // Built as a `Codec` in one method and an `Other` in another.
    assert_ne!(
        answer(&report, "tests/TwiceTest.php", 6, "encode").1,
        IN_TREE
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn use_function_names_the_function_a_bare_call_runs() {
    let dir = scratch();
    write(
        &dir,
        &[
            (
                "src/functions.php",
                "<?php\nnamespace Ramsey\\Uuid;\nfunction v1(): string { return ''; }\n",
            ),
            (
                "src/Other/functions.php",
                "<?php\nnamespace Ramsey\\Other;\nfunction v4(): string { return ''; }\n",
            ),
            (
                "tests/FunctionsTest.php",
                "<?php\nnamespace Ramsey\\Uuid\\Test;\n\
                 use function Ramsey\\Uuid\\v1;\nuse function Ramsey\\Uuid\\v4;\n\
                 function t() {\n\
                 \x20   v1();\n\
                 \x20   v4();\n\
                 }\n",
            ),
        ],
    );
    let report = analysed(&dir);
    assert_eq!(
        answer(&report, "tests/FunctionsTest.php", 6, "v1"),
        ("src/functions.php::v1", IN_TREE)
    );
    // `Ramsey\Uuid\v4` is not the tree's: the `v4` of `Ramsey\Other` is not it.
    assert_ne!(
        answer(&report, "tests/FunctionsTest.php", 7, "v4").1,
        IN_TREE
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_chain_on_a_return_two_classes_share_the_name_of_is_on_the_one_its_file_names() {
    // PHP-Parser declares a `Function_` builder in `Builder\` and a
    // `Function_` node in `Node\Stmt\`; `createFunctionBuilder()` in
    // `FunctionTest`, under `namespace PhpParser\Builder;`, builds the first.
    let dir = scratch();
    let test = |namespace: &str| {
        format!(
            "<?php\nnamespace {namespace};\nclass T {{\n\
             \x20   public function create() {{ return new Function_(); }}\n\
             \x20   public function t(): void {{ $this->create()->getNode(); }}\n}}\n"
        )
    };
    write(
        &dir,
        &[
            (
                "src/Builder/Function_.php",
                "<?php\nnamespace P\\Builder;\nclass Function_ { public function getNode(): string { return ''; } }\n",
            ),
            (
                "src/Stmt/Function_.php",
                "<?php\nnamespace P\\Stmt;\nclass Function_ { public function getNode(): string { return ''; } }\n",
            ),
            ("tests/Builder/T.php", &test("P\\Builder")),
            ("tests/Other/T.php", &test("P\\Other")),
        ],
    );
    let report = analysed(&dir);
    assert_eq!(
        answer(&report, "tests/Builder/T.php", 5, "getNode"),
        ("src/Builder/Function_.php::Function_::getNode", IN_TREE)
    );
    // `P\Other\Function_` is no class of the tree: neither one is it.
    assert_ne!(
        answer(&report, "tests/Other/T.php", 5, "getNode").1,
        IN_TREE
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_method_handing_back_this_goes_on_from_what_it_was_called_on() {
    // `->setDocComment(…)->addStmt($method1)` in PHP-Parser's `TraitTest`:
    // `Declaration::setDocComment` returns `$this`, and the `addStmt` called
    // is the `Trait_` builder's, not the abstract one of `Declaration`.
    let dir = scratch();
    write(
        &dir,
        &[
            (
                "src/Declaration.php",
                "<?php\nnamespace P;\nabstract class Declaration {\n\
                 \x20   abstract public function addStmt($stmt);\n\
                 \x20   public function setDoc($doc) { return $this; }\n\
                 \x20   public function reset($a) { if ($a) { return $this; } return new Other(); }\n}\n",
            ),
            (
                "src/Trait_.php",
                "<?php\nnamespace P;\nclass Trait_ extends Declaration { public function addStmt($stmt) { return 1; } }\n",
            ),
            (
                "src/Other.php",
                "<?php\nnamespace P;\nclass Other { public function addStmt($stmt) { return 2; } }\n",
            ),
            (
                "tests/T.php",
                "<?php\nnamespace P;\nfunction t() {\n\
                 \x20   $t = new Trait_();\n\
                 \x20   $t->setDoc('x')->addStmt(1);\n\
                 \x20   $t->reset(1)->addStmt(2);\n}\n",
            ),
        ],
    );
    let report = analysed(&dir);
    assert_eq!(
        answer(&report, "tests/T.php", 5, "addStmt"),
        ("src/Trait_.php::Trait_::addStmt", IN_TREE)
    );
    // `reset` hands back `$this` or an `Other`: not what it was called on.
    assert_ne!(
        answer(&report, "tests/T.php", 6, "addStmt").0,
        "src/Trait_.php::Trait_::addStmt"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_element_of_an_array_property_is_the_class_every_write_puts_there() {
    // PHP-Parser's `NodeTraverser` fills `$this->visitors` from a
    // `NodeVisitor ...$visitors` and a `NodeVisitor $visitor` only, and
    // `foreach ($this->visitors as $visitor)` calls `NodeVisitor`'s methods.
    let dir = scratch();
    write(
        &dir,
        &[
            (
                "src/NodeVisitor.php",
                "<?php\nnamespace P;\ninterface NodeVisitor { public function enterNode($node); }\n",
            ),
            (
                "src/Traverser.php",
                "<?php\nnamespace P;\nclass Traverser {\n\
                 \x20   protected array $visitors = [];\n\
                 \x20   protected array $handlers = [];\n\
                 \x20   public function __construct(NodeVisitor ...$visitors) { $this->visitors = $visitors; }\n\
                 \x20   public function add(NodeVisitor $visitor): void { $this->visitors[] = $visitor; }\n\
                 \x20   public function remove(NodeVisitor $visitor): void {\n\
                 \x20       array_splice($this->visitors, array_search($visitor, $this->visitors), 1, []);\n\
                 \x20   }\n\
                 \x20   public function handle(NodeVisitor $h, $any): void { $this->handlers[] = $h; $this->handlers[] = $any; }\n\
                 \x20   public function traverse($node): void {\n\
                 \x20       foreach ($this->visitors as $visitor) { $visitor->enterNode($node); }\n\
                 \x20       foreach ($this->handlers as $handler) { $handler->enterNode($node); }\n\
                 \x20   }\n}\n",
            ),
        ],
    );
    let report = analysed(&dir);
    assert_eq!(
        answer(&report, "src/Traverser.php", 13, "enterNode"),
        ("src/NodeVisitor.php::NodeVisitor::enterNode", IN_TREE)
    );
    // One write of `handlers` puts something untyped there.
    assert_ne!(
        answer(&report, "src/Traverser.php", 14, "enterNode").1,
        IN_TREE
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_abstract_factory_returns_the_class_all_its_overrides_build_extend() {
    // `getParser(Lexer $lexer)` is abstract in PHP-Parser's
    // `ParserTestAbstract`; `Php7Test` returns `new Php7($lexer)` and
    // `Php8Test` `new Php8($lexer)`, both `ParserAbstract`s.
    let dir = scratch();
    let base = |name: &str, factory: &str| {
        format!(
            "<?php\nnamespace P;\nabstract class {name} {{\n\
             \x20   abstract protected function {factory}();\n\
             \x20   public function t(): void {{ $p = $this->{factory}(); $p->parse('x'); }}\n}}\n"
        )
    };
    let below = |name: &str, base: &str, factory: &str, built: &str| {
        format!(
            "<?php\nnamespace P;\nclass {name} extends {base} {{ protected function {factory}() {{ return new {built}(); }} }}\n"
        )
    };
    write(
        &dir,
        &[
            (
                "src/ParserAbstract.php",
                "<?php\nnamespace P;\nabstract class ParserAbstract { public function parse($code) { return []; } }\n",
            ),
            ("src/Php7.php", "<?php\nnamespace P;\nclass Php7 extends ParserAbstract {}\n"),
            ("src/Php8.php", "<?php\nnamespace P;\nclass Php8 extends ParserAbstract {}\n"),
            (
                "src/Other.php",
                "<?php\nnamespace P;\nclass Other { public function parse($code) { return []; } }\n",
            ),
            ("tests/ParserTestAbstract.php", &base("ParserTestAbstract", "getParser")),
            ("tests/Php7Test.php", &below("Php7Test", "ParserTestAbstract", "getParser", "Php7")),
            ("tests/Php8Test.php", &below("Php8Test", "ParserTestAbstract", "getParser", "Php8")),
            ("tests/MixedTestAbstract.php", &base("MixedTestAbstract", "make")),
            ("tests/AnyTest.php", &below("AnyTest", "MixedTestAbstract", "make", "Php7")),
            ("tests/OtherTest.php", &below("OtherTest", "MixedTestAbstract", "make", "Other")),
        ],
    );
    let report = analysed(&dir);
    assert_eq!(
        answer(&report, "tests/ParserTestAbstract.php", 5, "parse"),
        ("src/ParserAbstract.php::ParserAbstract::parse", IN_TREE)
    );
    // A `Php7` or an `Other`: no one class is both.
    assert_ne!(
        answer(&report, "tests/MixedTestAbstract.php", 5, "parse").1,
        IN_TREE
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_bare_call_is_the_function_its_namespace_declares_and_never_a_method() {
    // `canonicalize($code)` in PHP-Parser's tests, in `namespace PhpParser;`:
    // `test/bootstrap.php` declares `PhpParser\canonicalize`, and two test
    // classes a private method of that name a bare call never reaches.
    let dir = scratch();
    write(
        &dir,
        &[
            (
                "test/bootstrap.php",
                "<?php\nnamespace N;\nfunction canonicalize($s) { return $s; }\nfunction twice($s) { return $s; }\n",
            ),
            (
                "test/N/DumperTest.php",
                "<?php\nnamespace N;\nclass DumperTest { private function canonicalize($s) { return $s; } }\n",
            ),
            ("test/global.php", "<?php\nfunction twice($s) { return $s; }\n"),
            (
                "test/N/CodeTest.php",
                "<?php\nnamespace N;\nclass CodeTest {\n\
                 \x20   public function t() { return canonicalize('x'); }\n\
                 \x20   public function u() { return twice('x'); }\n}\n",
            ),
            (
                "test/M/OtherTest.php",
                "<?php\nnamespace M;\nfunction t() { return canonicalize('x'); }\n",
            ),
        ],
    );
    let report = analysed(&dir);
    assert_eq!(
        answer(&report, "test/N/CodeTest.php", 4, "canonicalize"),
        ("test/bootstrap.php::canonicalize", IN_TREE)
    );
    // A global `twice` too: PHP takes it where `N\twice` was never loaded.
    assert_ne!(
        answer(&report, "test/N/CodeTest.php", 5, "twice").0,
        "test/bootstrap.php::twice"
    );
    // `M\canonicalize` is declared nowhere.
    assert_ne!(
        answer(&report, "test/M/OtherTest.php", 3, "canonicalize").1,
        IN_TREE
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_clone_is_an_object_of_the_class_it_was_cloned_from() {
    // `(clone $builder)->as('bar')` in PHP-Parser's `TraitUseAdaptationTest`,
    // and `$node = clone $origNode;` in its `CloningVisitor`.
    let dir = scratch();
    write(
        &dir,
        &[
            (
                "src/Builder.php",
                "<?php\nnamespace P;\nclass Builder { public function as($n) { return $n; } }\n",
            ),
            (
                "tests/T.php",
                "<?php\nnamespace P;\n\
                 function t(Builder $b) {\n\
                 \x20   (clone $b)->as('x');\n\
                 \x20   $c = clone $b;\n\
                 \x20   $c->as('y');\n}\n\
                 function u($b) { (clone $b)->as('x'); }\n",
            ),
        ],
    );
    let report = analysed(&dir);
    assert_eq!(
        answer(&report, "tests/T.php", 4, "as"),
        ("src/Builder.php::Builder::as", IN_TREE)
    );
    assert_eq!(
        answer(&report, "tests/T.php", 6, "as"),
        ("src/Builder.php::Builder::as", IN_TREE)
    );
    // `$b` is written with no type.
    assert_ne!(answer(&report, "tests/T.php", 8, "as").1, IN_TREE);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_class_alias_builds_the_class_and_not_the_stub_declared_under_if_false() {
    // `class_alias(UseItem::class, Stmt\UseUse::class);` in PHP-Parser's
    // `Node/UseItem.php`; `Node/Stmt/UseUse.php` declares `class UseUse`
    // inside `if (false)`, which PHP never runs.
    let dir = scratch();
    write(
        &dir,
        &[
            (
                "src/Node/UseItem.php",
                "<?php\nnamespace P\\Node;\n\
                 class UseItem { public function __construct($n) {} }\n\
                 class_alias(UseItem::class, Stmt\\UseUse::class);\n\
                 if (\\PHP_VERSION_ID > 1) { class_alias(UseItem::class, Stmt\\OldUse::class); }\n",
            ),
            (
                "src/Node/Stmt/UseUse.php",
                "<?php\nnamespace P\\Node\\Stmt;\nif (false) { class UseUse extends \\P\\Node\\UseItem {} }\n",
            ),
            (
                "src/Node/Stmt/OldUse.php",
                "<?php\nnamespace P\\Node\\Stmt;\nif (false) { class OldUse extends \\P\\Node\\UseItem {} }\n",
            ),
            (
                "tests/T.php",
                "<?php\nnamespace P;\nuse P\\Node\\Stmt;\n\
                 function t() {\n\
                 \x20   new Stmt\\UseUse(1);\n\
                 \x20   new Stmt\\OldUse(2);\n}\n",
            ),
        ],
    );
    let report = analysed(&dir);
    let (built, how) = answer(&report, "tests/T.php", 5, "UseItem");
    assert!(
        built.starts_with("src/Node/UseItem.php::UseItem"),
        "{built}"
    );
    assert_eq!(how, IN_TREE);
    // An alias given under a condition is not one PHP gives every time.
    assert!(!report
        .call_edges
        .iter()
        .any(|e| e.file_path == "tests/T.php"
            && e.line_number == 6
            && e.callee.starts_with("src/Node/UseItem.php")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_local_filled_by_a_call_written_in_another_case_holds_what_it_returns() {
    // `$node = (new NodeFinder())->findFirstInstanceof(…)` in PHP-Parser's
    // `NodeConnectingVisitorTest`, which declares `findFirstInstanceOf`.
    let dir = scratch();
    write(
        &dir,
        &[
            (
                "src/Node.php",
                "<?php\nnamespace P;\ninterface Node { public function getAttribute($k); }\n",
            ),
            (
                "src/Finder.php",
                "<?php\nnamespace P;\nclass Finder {\n\
                 \x20   public function findFirstInstanceOf($n): ?Node { return null; }\n\
                 \x20   public function findAll($n): ?Node { return null; }\n\
                 \x20   public function FindALL($n): ?Node { return null; }\n}\n",
            ),
            (
                "tests/T.php",
                "<?php\nnamespace P;\nfunction t() {\n\
                 \x20   $node = (new Finder())->findFirstInstanceof([]);\n\
                 \x20   $node->getAttribute('parent');\n\
                 \x20   $all = (new Finder())->findall([]);\n\
                 \x20   $all->getAttribute('parent');\n}\n",
            ),
        ],
    );
    let report = analysed(&dir);
    assert_eq!(
        answer(&report, "tests/T.php", 5, "getAttribute"),
        ("src/Node.php::Node::getAttribute", IN_TREE)
    );
    // `findall` is declared under two other spellings: which one is not said.
    assert_ne!(answer(&report, "tests/T.php", 7, "getAttribute").1, IN_TREE);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_parameter_or_a_catch_typed_with_a_shared_name_is_the_class_the_file_names() {
    // `pScalar_String(Scalar\String_ $node)` in PHP-Parser's `Standard`
    // printer, beside `Node\Expr\Cast\String_`; `catch (Error $e)` in its
    // `ParserAbstract`, beside `Node\Expr\Error`.
    let dir = scratch();
    let class = |namespace: &str, name: &str, member: &str| {
        format!("<?php\nnamespace {namespace};\nclass {name} {{ public function {member}() {{ return 1; }} }}\n")
    };
    write(
        &dir,
        &[
            ("src/Scalar/String_.php", &class("P\\Scalar", "String_", "kind")),
            ("src/Cast/String_.php", &class("P\\Cast", "String_", "kind")),
            ("src/Error.php", &class("P", "Error", "getStartLine")),
            ("src/Expr/Error.php", &class("P\\Expr", "Error", "getStartLine")),
            (
                "src/Printer.php",
                "<?php\nnamespace P;\nuse P\\Scalar;\nclass Printer {\n\
                 \x20   public function p(Scalar\\String_ $node) { return $node->kind(); }\n\
                 \x20   public function q() { try { $this->p(null); } catch (Error $e) { $e->getStartLine(); } }\n\
                 \x20   public function r() { try { $this->p(null); } catch (Error | \\LogicException $e) { $e->getStartLine(); } }\n}\n",
            ),
        ],
    );
    let report = analysed(&dir);
    assert_eq!(
        answer(&report, "src/Printer.php", 5, "kind"),
        ("src/Scalar/String_.php::String_::kind", IN_TREE)
    );
    assert_eq!(
        answer(&report, "src/Printer.php", 6, "getStartLine"),
        ("src/Error.php::Error::getStartLine", IN_TREE)
    );
    // Either class of two: the catch says no one.
    assert_ne!(
        answer(&report, "src/Printer.php", 7, "getStartLine").1,
        IN_TREE
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_static_call_reaches_the_base_declaring_it_unless_the_base_is_declared_under_a_condition() {
    // `FullyQualified::concat(…)` in PHP-Parser's `NameContext` runs `Name`'s;
    // `Token::tokenize($code)` runs `PhpToken`'s on PHP 8, where
    // `TokenPolyfill` is `class TokenPolyfill extends \PhpToken {}`.
    let dir = scratch();
    write(
        &dir,
        &[
            (
                "src/Node/Name.php",
                "<?php\nnamespace P\\Node;\nclass Name { public static function concat($a, $b) { return $a; } }\n",
            ),
            (
                "src/Node/Name/FullyQualified.php",
                "<?php\nnamespace P\\Node\\Name;\nuse P\\Node\\Name;\nclass FullyQualified extends Name {}\n",
            ),
            (
                "src/Internal/Polyfill.php",
                "<?php\nnamespace P\\Internal;\n\
                 if (\\PHP_VERSION_ID >= 80000) { class Polyfill extends \\PhpToken {} return; }\n\
                 class Polyfill {\n\
                 \x20   public static function tokenize($c) { return []; }\n\
                 \x20   public function is($k) { return true; }\n}\n",
            ),
            ("src/Token.php", "<?php\nnamespace P;\nclass Token extends Internal\\Polyfill {}\n"),
            (
                "src/NameContext.php",
                "<?php\nnamespace P;\nuse P\\Node\\Name\\FullyQualified;\nclass NameContext {\n\
                 \x20   public function a() { return FullyQualified::concat('a', 'b'); }\n\
                 \x20   public function b() { return Token::tokenize('x'); }\n\
                 \x20   public function c(Token $t) { return $t->is(1); }\n}\n",
            ),
        ],
    );
    let report = analysed(&dir);
    assert_eq!(
        answer(&report, "src/NameContext.php", 5, "concat"),
        ("src/Node/Name.php::Name::concat", IN_TREE)
    );
    assert_ne!(
        answer(&report, "src/NameContext.php", 6, "tokenize").1,
        IN_TREE
    );
    assert_ne!(answer(&report, "src/NameContext.php", 7, "is").1, IN_TREE);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_property_read_the_statement_after_it_was_built_into_holds_that_object() {
    // `$self->semValue = new Stmt\Namespace_(…);` then
    // `$self->semValue->setAttribute('kind', …);` in PHP-Parser's `Php8`.
    let dir = scratch();
    write(
        &dir,
        &[
            (
                "src/Ns.php",
                "<?php\nnamespace P;\nclass Ns { public function setAttribute($k, $v) {} }\n",
            ),
            (
                "src/Other.php",
                "<?php\nnamespace P;\nclass Other { public function setAttribute($k, $v) {} }\n",
            ),
            (
                "src/Parser.php",
                "<?php\nnamespace P;\nclass Parser {\n\
                 \x20   protected $semValue;\n\
                 \x20   public function a() {\n\
                 \x20       $this->semValue = new Ns();\n\
                 \x20       $this->semValue->setAttribute('kind', 1);\n\
                 \x20   }\n\
                 \x20   public function b() {\n\
                 \x20       $this->semValue = new Ns();\n\
                 \x20       $this->reset();\n\
                 \x20       $this->semValue->setAttribute('kind', 2);\n\
                 \x20   }\n\
                 \x20   public function reset() { $this->semValue = new Other(); }\n}\n",
            ),
        ],
    );
    let report = analysed(&dir);
    assert_eq!(
        answer(&report, "src/Parser.php", 7, "setAttribute"),
        ("src/Ns.php::Ns::setAttribute", IN_TREE)
    );
    // `reset()` ran in between, and builds an `Other` there.
    assert_ne!(
        answer(&report, "src/Parser.php", 12, "setAttribute").0,
        "src/Ns.php::Ns::setAttribute"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_private_property_given_one_class_or_null_holds_that_class() {
    // `private $previous;` in PHP-Parser's `NodeConnectingVisitor`, written
    // `null` in `beforeTraverse` and `$node` in `leaveNode(Node $node)`.
    let dir = scratch();
    let visitor = |name: &str, second: &str| {
        format!(
            "<?php\nnamespace P;\nclass {name} {{\n\
             \x20   private $previous;\n\
             \x20   public function before() {{ $this->previous = null; }}\n\
             \x20   public function leave(Node $node, $any) {{ $this->previous = {second}; }}\n\
             \x20   public function enter() {{ $this->previous->getAttribute('next'); }}\n}}\n"
        )
    };
    write(
        &dir,
        &[
            (
                "src/Node.php",
                "<?php\nnamespace P;\ninterface Node { public function getAttribute($k); }\n",
            ),
            ("src/Connecting.php", &visitor("Connecting", "$node")),
            ("src/Loose.php", &visitor("Loose", "$any")),
        ],
    );
    let report = analysed(&dir);
    assert_eq!(
        answer(&report, "src/Connecting.php", 7, "getAttribute"),
        ("src/Node.php::Node::getAttribute", IN_TREE)
    );
    // One write puts there what the source writes no class for.
    assert_ne!(
        answer(&report, "src/Loose.php", 7, "getAttribute").1,
        IN_TREE
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn instanceof_first_of_the_conditions_types_the_conditions_after_it() {
    // `if ($prop instanceof PropertyItem && $name === $prop->name->toString())`
    // in PHP-Parser's `ClassLike`.
    let dir = scratch();
    write(
        &dir,
        &[
            (
                "src/Item.php",
                "<?php\nnamespace P;\nclass Item {\n\
                 \x20   public function name(): string { return ''; }\n\
                 \x20   public function label(): string { return ''; }\n}\n",
            ),
            (
                "src/Finder.php",
                "<?php\nnamespace P;\nfunction find($prop, $name) {\n\
                 \x20   if ($prop instanceof Item && $name === $prop->name()) { return 1; }\n\
                 \x20   if ($prop->label() && $prop instanceof Item) { return 2; }\n}\n",
            ),
        ],
    );
    let report = analysed(&dir);
    assert_eq!(
        answer(&report, "src/Finder.php", 4, "name"),
        ("src/Item.php::Item::name", IN_TREE)
    );
    // The call comes before the test.
    assert_ne!(answer(&report, "src/Finder.php", 5, "label").1, IN_TREE);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_loop_over_constructions_of_several_classes_names_nothing_they_override_each() {
    // `$emulators = [new FnTokenEmulator(), new MatchTokenEmulator(), …]`
    // in PHP-Parser's `Emulative`: every one a `TokenEmulator`, and each
    // declaring its own `getPhpVersion`. Which one runs is the element's.
    let dir = scratch();
    write(
        &dir,
        &[(
            "src/E.php",
            "<?php\nnamespace P;\n\
             abstract class E { abstract public function v(): int; }\n\
             class A extends E { public function v(): int { return 1; } }\n\
             class B extends E { public function v(): int { return 2; } }\n\
             function emulate() {\n\
             \x20   $es = [\n\
             \x20       new A(),\n\
             \x20       new B(),\n\
             \x20   ];\n\
             \x20   foreach ($es as $e) { $e->v(); }\n}\n",
        )],
    );
    let report = analysed(&dir);
    assert_ne!(answer(&report, "src/E.php", 11, "v").1, IN_TREE);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_parameter_typed_with_a_shared_name_says_nothing_once_assigned_or_rebound_by_a_closure() {
    // `$node = new Cast\String_();` after `Scalar\String_ $node` holds the
    // other class, and `function ($node)` in `array_map` a parameter of its own.
    let dir = scratch();
    write(
        &dir,
        &[
            (
                "src/Cast/String_.php",
                "<?php\nnamespace P\\Cast;\nclass String_ { public function kind() { return 2; } }\n",
            ),
            (
                "src/Scalar/String_.php",
                "<?php\nnamespace P\\Scalar;\nclass String_ { public function kind() { return 1; } }\n",
            ),
            (
                "src/Printer.php",
                "<?php\nnamespace P;\nuse P\\Scalar;\nuse P\\Cast;\nclass Printer {\n\
                 \x20   public function p(Scalar\\String_ $node) {\n\
                 \x20       $node = new Cast\\String_();\n\
                 \x20       return $node->kind();\n\
                 \x20   }\n\
                 \x20   public function q(Scalar\\String_ $node, array $xs) {\n\
                 \x20       return array_map(function ($node) {\n\
                 \x20           return $node->kind();\n\
                 \x20       }, $xs);\n\
                 \x20   }\n}\n",
            ),
        ],
    );
    let report = analysed(&dir);
    for line in [8, 12] {
        assert_ne!(
            answer(&report, "src/Printer.php", line, "kind").0,
            "src/Scalar/String_.php::String_::kind",
            "line {line}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_array_property_written_through_a_pattern_or_a_computed_name_holds_no_known_class() {
    // `[$x, $this->vs] = [1, [new Bad()]]`, `$this->{$p}[] = new Bad()` and
    // `foreach ($all as $this->vs)` each put there what no typed write says.
    for write_it in [
        "public function swap(): void { [$x, $this->vs] = [1, [new Bad()]]; }",
        "public function dyn(string $p): void { $this->{$p}[] = new Bad(); }",
        "public function fill(array $all): void { foreach ($all as $this->vs) {} }",
    ] {
        let dir = scratch();
        let class = format!(
            "<?php\nnamespace P;\nclass T {{\n\
             \x20   protected array $vs = [];\n\
             \x20   public function add(V $v): void {{ $this->vs[] = $v; }}\n\
             \x20   {write_it}\n\
             \x20   public function run(): void {{ foreach ($this->vs as $v) {{ $v->enter(); }} }}\n}}\n"
        );
        write(
            &dir,
            &[
                (
                    "src/Bad.php",
                    "<?php\nnamespace P;\nclass Bad { public function enter() { return 0; } }\n",
                ),
                (
                    "src/V.php",
                    "<?php\nnamespace P;\ninterface V { public function enter(); }\n",
                ),
                ("src/T.php", &class),
            ],
        );
        assert_ne!(
            answer(&analysed(&dir), "src/T.php", 7, "enter").1,
            IN_TREE,
            "{write_it}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_private_property_written_on_another_object_or_through_a_pattern_holds_no_known_class() {
    // `$c = new self(); $c->previous = new Bad();` writes the property of an
    // object `$this` may be later; `[$this->previous] = [new Bad()]` writes it
    // through a pattern.
    for write_it in [
        "public static function make(): self { $c = new self(); $c->previous = new Bad(); return $c; }",
        "public function load() { [$this->previous] = [new Bad()]; }",
    ] {
        let dir = scratch();
        let class = format!(
            "<?php\nnamespace P;\nclass C {{\n\
             \x20   private $previous;\n\
             \x20   public function leave(Node $node) {{ $this->previous = $node; }}\n\
             \x20   {write_it}\n\
             \x20   public function enter() {{ return $this->previous->getAttribute('x'); }}\n}}\n"
        );
        write(
            &dir,
            &[
                (
                    "src/Bad.php",
                    "<?php\nnamespace P;\nclass Bad { public function getAttribute($k) { return 0; } }\n",
                ),
                (
                    "src/Node.php",
                    "<?php\nnamespace P;\ninterface Node { public function getAttribute($k); }\n",
                ),
                ("src/C.php", &class),
            ],
        );
        assert_ne!(
            answer(&analysed(&dir), "src/C.php", 7, "getAttribute").1,
            IN_TREE,
            "{write_it}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_property_read_in_a_closure_or_after_another_call_is_not_the_object_built_before() {
    // The closure runs after `$this->semValue = new B();`, and `reset()`
    // runs before the read written after it.
    let dir = scratch();
    write(
        &dir,
        &[
            (
                "src/A.php",
                "<?php\nnamespace P;\nclass A { public function m() { return 1; } }\n",
            ),
            (
                "src/B.php",
                "<?php\nnamespace P;\nclass B { public function m() { return 2; } }\n",
            ),
            (
                "src/Parser.php",
                "<?php\nnamespace P;\nclass Parser {\n\
                 \x20   protected $semValue;\n\
                 \x20   public function a() {\n\
                 \x20       $this->semValue = new A();\n\
                 \x20       $cb = function () { return $this->semValue->m(); };\n\
                 \x20       $this->semValue = new B();\n\
                 \x20       return $cb();\n\
                 \x20   }\n\
                 \x20   public function b() {\n\
                 \x20       $this->semValue = new A();\n\
                 \x20       f($this->reset(), $this->semValue->m());\n\
                 \x20   }\n\
                 \x20   public function reset() { $this->semValue = new B(); }\n}\n",
            ),
        ],
    );
    let report = analysed(&dir);
    assert_ne!(
        answer(&report, "src/Parser.php", 7, "m").0,
        "src/A.php::A::m"
    );
    assert_ne!(
        answer(&report, "src/Parser.php", 13, "m").0,
        "src/A.php::A::m"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_method_written_static_returns_what_it_was_called_on() {
    // `with(): static` runs on a `Sub`, and hands back a `Sub`: `body()` is
    // the one `Sub` declares, not `Msg`'s.
    let dir = scratch();
    write(
        &dir,
        &[
            (
                "src/A/Msg.php",
                "<?php\nnamespace P\\A;\nclass Msg {\n\
                 \x20   public function with(): static { $n = clone $this; return $n; }\n\
                 \x20   public function body() { return 1; }\n}\n",
            ),
            (
                "src/A/Sub.php",
                "<?php\nnamespace P\\A;\nclass Sub extends Msg { public function body() { return 2; } }\n",
            ),
            (
                "src/B/Msg.php",
                "<?php\nnamespace P\\B;\nclass Msg { public function body() { return 3; } }\n",
            ),
            (
                "src/T.php",
                "<?php\nnamespace P;\nuse P\\A\\Sub;\nfunction t(Sub $s) {\n\
                 \x20   return $s->with()->body();\n}\n",
            ),
        ],
    );
    let report = analysed(&dir);
    assert_ne!(
        answer(&report, "src/T.php", 5, "body").0,
        "src/A/Msg.php::Msg::body"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_abstract_factory_says_nothing_where_an_override_hides_in_a_trait_a_case_or_an_anonymous_class(
) {
    // A third override returns an `Other`: brought by a trait, written
    // `GetParser` — PHP's names have no case — or in `new class extends Base`.
    let others: [(&str, &str); 3] = [
        (
            "tests/OtherTest.php",
            "<?php\nnamespace P;\nclass OtherTest extends Base { use MakesOther; }\n",
        ),
        (
            "tests/OtherTest.php",
            "<?php\nnamespace P;\nclass OtherTest extends Base { protected function GetParser() { return new Other(); } }\n",
        ),
        (
            "tests/OtherTest.php",
            "<?php\nnamespace P;\nfunction make() { return new class extends Base { protected function getParser() { return new Other(); } }; }\n",
        ),
    ];
    for other in others {
        let dir = scratch();
        write(
            &dir,
            &[
                (
                    "src/Other.php",
                    "<?php\nnamespace P;\nclass Other { public function parse($code) { return 1; } }\n",
                ),
                (
                    "src/ParserAbstract.php",
                    "<?php\nnamespace P;\nabstract class ParserAbstract { public function parse($code) { return []; } }\n",
                ),
                ("src/Php7.php", "<?php\nnamespace P;\nclass Php7 extends ParserAbstract {}\n"),
                ("src/Php8.php", "<?php\nnamespace P;\nclass Php8 extends ParserAbstract {}\n"),
                (
                    "tests/Base.php",
                    "<?php\nnamespace P;\nabstract class Base {\n\
                     \x20   abstract protected function getParser();\n\
                     \x20   public function t(): void { $p = $this->getParser(); $p->parse('x'); }\n}\n",
                ),
                (
                    "tests/MakesOther.php",
                    "<?php\nnamespace P;\ntrait MakesOther { protected function getParser() { return new Other(); } }\n",
                ),
                (
                    "tests/Php7Test.php",
                    "<?php\nnamespace P;\nclass Php7Test extends Base { protected function getParser() { return new Php7(); } }\n",
                ),
                (
                    "tests/Php8Test.php",
                    "<?php\nnamespace P;\nclass Php8Test extends Base { protected function getParser() { return new Php8(); } }\n",
                ),
                other,
            ],
        );
        assert_ne!(
            answer(&analysed(&dir), "tests/Base.php", 5, "parse").1,
            IN_TREE,
            "{}",
            other.1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_class_alias_leaves_a_class_the_tree_declares_outright_under_that_name() {
    // `class_alias(A::class, 'P\B')` beside a `class B` of the tree: which
    // one PHP declares first is decided when it runs.
    let dir = scratch();
    write(
        &dir,
        &[
            (
                "src/A.php",
                "<?php\nnamespace P;\n\
                 class A { public function __construct() {} public static function make() { return 1; } }\n\
                 class_alias(A::class, 'P\\B');\n",
            ),
            (
                "src/B.php",
                "<?php\nnamespace P;\n\
                 class B { public function __construct() {} public static function make() { return 2; } }\n",
            ),
            (
                "src/T.php",
                "<?php\nnamespace P;\nfunction t() {\n\x20   new B();\n\x20   return B::make();\n}\n",
            ),
        ],
    );
    let report = analysed(&dir);
    assert!(!answer(&report, "src/T.php", 4, "")
        .0
        .starts_with("src/A.php"));
    assert_ne!(
        answer(&report, "src/T.php", 5, "make").0,
        "src/A.php::A::make"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An UNQUALIFIED CALL IS NEVER A METHOD in PHP: `substr($s, 7)` written in a
/// method of monolog's `Utils`, which declares `static function substr`,
/// runs the namespace's function, else PHP's own. `self::substr(…)` is the
/// method.
#[test]
fn an_unqualified_call_is_a_function_and_never_a_method_of_its_class() {
    let dir = scratch();
    write(
        &dir,
        &[(
            "src/Utils.php",
            "<?php\nnamespace Acme;\nclass Utils\n{\n    public static function substr(string $s, int $at): string\n    {\n        return '';\n    }\n\n    public static function clean(string $url): string\n    {\n        $url = substr($url, 7);\n        return self::substr($url, 1);\n    }\n}\n",
        )],
    );
    let report = analysed(&dir);
    let (bare, how) = answer(&report, "src/Utils.php", 12, "substr");
    assert!(how != IN_TREE, "a bare call is no method: {bare} {how:?}");
    assert_eq!(
        answer(&report, "src/Utils.php", 13, "substr"),
        ("src/Utils.php::Utils::substr", IN_TREE)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `$this->handleError(...)` is PHP 8.1's first-class callable: it builds a
/// `Closure`, and calls nothing on its line. `$this->handleError(1)` calls.
#[test]
fn a_first_class_callable_is_a_reference_and_not_a_call() {
    let dir = scratch();
    write(
        &dir,
        &[(
            "src/Handler.php",
            "<?php\nnamespace Acme;\nclass Handler\n{\n    public function handleError(int $code): bool\n    {\n        return true;\n    }\n\n    public function register(): void\n    {\n        set_error_handler($this->handleError(...));\n        $this->handleError(1);\n    }\n}\n",
        )],
    );
    let report = analysed(&dir);
    let on = |line| {
        report
            .call_edges
            .iter()
            .filter(|e| e.file_path == "src/Handler.php" && e.line_number == line)
            .filter(|e| e.callee.ends_with("handleError"))
            .count()
    };
    assert_eq!(on(12), 0, "a reference is no call");
    assert_eq!(
        answer(&report, "src/Handler.php", 13, "handleError"),
        ("src/Handler.php::Handler::handleError", IN_TREE)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `use DateTimeImmutable;` names PHP's own class, the global one: the tree's
/// `Acme\DateTimeImmutable`, in a file of that name, is another class, and
/// `new DateTimeImmutable("@0")` leaves the tree. `use Acme\DateTimeImmutable
/// as Ours;` beside it binds `Ours`, and `new Ours(…)` is the tree's.
#[test]
fn a_use_of_a_global_name_is_the_global_class_and_an_alias_its_own() {
    let dir = scratch();
    write(
        &dir,
        &[
            (
                "src/DateTimeImmutable.php",
                "<?php\nnamespace Acme;\nclass DateTimeImmutable extends \\DateTimeImmutable\n{\n    public function __construct(string $at)\n    {\n    }\n}\n",
            ),
            (
                "tests/FormatterTest.php",
                "<?php\nnamespace Acme\\Tests;\n\nuse DateTimeImmutable;\nuse Acme\\DateTimeImmutable as Ours;\n\nclass FormatterTest\n{\n    public function testIt(): void\n    {\n        $a = new DateTimeImmutable(\"@0\");\n        $b = new Ours(\"@0\");\n    }\n}\n",
            ),
        ],
    );
    let report = analysed(&dir);
    let (_, global) = answer(&report, "tests/FormatterTest.php", 11, "DateTimeImmutable");
    assert_eq!(global, OUTSIDE);
    let (ours, how) = answer(&report, "tests/FormatterTest.php", 12, "DateTimeImmutable");
    assert_eq!(
        (ours, how),
        ("src/DateTimeImmutable.php::DateTimeImmutable", IN_TREE)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `use Foo;` where the tree declares `Foo` outside every namespace — and an
/// `Acme\Foo` beside it — is the tree's global class, not PHP's.
#[test]
fn a_use_of_a_global_name_the_tree_declares_is_the_tree_s() {
    let dir = scratch();
    write(
        &dir,
        &[
            ("src/Foo.php", "<?php\nclass Foo\n{\n    public function __construct()\n    {\n    }\n}\n"),
            (
                "lib/Acme/Foo.php",
                "<?php\nnamespace Acme;\n\nclass Foo\n{\n    public function __construct()\n    {\n    }\n}\n",
            ),
            (
                "tests/T.php",
                "<?php\nnamespace X;\n\nuse Foo;\n\nclass T\n{\n    public function testIt(): void\n    {\n        $a = new Foo();\n    }\n}\n",
            ),
        ],
    );
    let report = analysed(&dir);
    let (callee, how) = answer(&report, "tests/T.php", 10, "Foo");
    assert_eq!(how, IN_TREE, "{callee}");
    assert!(callee.starts_with("src/Foo.php::Foo"), "{callee}");
    let _ = std::fs::remove_dir_all(&dir);
}
