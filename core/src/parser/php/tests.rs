//! PHP: what one file gives.

use super::*;

/// Parse `source` as PHP.
fn parse(source: &str) -> tree_sitter::Tree {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_php::LANGUAGE_PHP.into())
        .unwrap();
    parser.parse(source, None).unwrap()
}

/// Entities, dependencies and calls of one file.
fn facts(source: &str) -> (Vec<Entity>, Vec<Dependency>, Vec<CallEdge>) {
    let tree = parse(source);
    let (mut entities, mut dependencies, mut calls) = (Vec::new(), Vec::new(), Vec::new());
    let parents = crate::parser::parents::Parents::install(&tree);
    extract_core_facts(
        &tree,
        source,
        "a.php",
        &mut entities,
        &mut dependencies,
        Some(&mut calls),
    );
    drop(parents);
    (entities, dependencies, calls)
}

const SAMPLE: &str = r#"<?php
namespace App\Services;

use App\Models\User;
use App\Support\{Str, Arr as A};
use function App\Support\helper;

final class Billing extends Base implements Payable, \Countable
{
    use Loggable;

    public function __construct(private User $user) { parent::__construct(); }

    public static function charge(User $u, int $cents = 0): bool
    {
        if (isset($u->id)) { self::record($cents); }
        $b = new Billing($u);
        $b->send(helper($cents));
        A::first([]);
        \strlen('x');
        return $this->user->save();
    }

    private function send(string $s): void {}
}

function top_level(int $x): int { return $x; }
"#;

#[test]
fn declarations_are_named_after_the_file_and_their_class() {
    let (entities, _, _) = facts(SAMPLE);
    let named: Vec<(&str, &EntityKind)> = entities
        .iter()
        .map(|e| (e.qualified_name.as_str(), &e.entity_type))
        .collect();
    assert!(named.contains(&("a.php::Billing", &EntityKind::Class)));
    assert!(named.contains(&("a.php::Billing::charge", &EntityKind::Method)));
    assert!(named.contains(&("a.php::top_level", &EntityKind::Function)));
    let charge = entities.iter().find(|e| e.name == "charge").unwrap();
    assert_eq!(charge.parameters, ["u", "cents"]);
    let send = entities.iter().find(|e| e.name == "send").unwrap();
    assert_eq!(send.visibility, Visibility::Private);
}

#[test]
fn a_use_imports_its_class_and_a_use_function_imports_nothing() {
    let (_, dependencies, _) = facts(SAMPLE);
    let imports: Vec<&str> = dependencies
        .iter()
        .filter(|d| d.dep_type == DependencyType::Imports)
        .map(|d| d.target.as_str())
        .collect();
    assert_eq!(
        imports,
        ["App.Models.User", "App.Support.Str", "App.Support.Arr"]
    );
    let supertypes: Vec<(&str, &DependencyType)> = dependencies
        .iter()
        .filter(|d| d.dep_type != DependencyType::Imports)
        .map(|d| (d.target.as_str(), &d.dep_type))
        .collect();
    assert!(supertypes.contains(&("App.Services.Base", &DependencyType::Extends)));
    assert!(supertypes.contains(&("App.Services.Payable", &DependencyType::Implements)));
    assert!(supertypes.contains(&("Countable", &DependencyType::Implements)));
    assert!(supertypes.contains(&("App.Services.Loggable", &DependencyType::Extends)));
}

#[test]
fn calls_are_written_as_the_resolver_reads_java_and_csharp() {
    let (_, _, calls) = facts(SAMPLE);
    let written: Vec<&str> = calls.iter().map(|c| c.callee.as_str()).collect();
    for expected in [
        "super.__construct",
        "this.record",
        "new App.Services.Billing",
        "b.send",
        // `use function App\Support\helper;` names the function `helper()` runs.
        "App.Support.helper",
        "App.Support.Arr.first",
        "strlen",
        "this.user.save",
    ] {
        assert!(written.contains(&expected), "{expected} in {written:?}");
    }
    assert!(
        !written.contains(&"isset"),
        "a language construct is no call"
    );
}

#[test]
fn a_typed_parameter_a_promoted_property_and_a_construction_say_their_class() {
    let tree = parse(SAMPLE);
    let parents = crate::parser::parents::Parents::install(&tree);
    let typed = collect_typed_names(&tree, SAMPLE);
    let fields = collect_fields(&tree, SAMPLE);
    drop(parents);
    let names: Vec<(&str, &str)> = typed
        .iter()
        .map(|(_, _, n, t)| (n.as_str(), t.as_str()))
        .collect();
    assert!(names.contains(&("u", "User")));
    assert!(names.contains(&("b", "Billing")));
    assert!(
        !names.iter().any(|(n, _)| *n == "cents"),
        "a scalar names no class"
    );
    assert!(fields.contains(&("Billing".into(), "user".into(), "User".into())));
    assert_eq!(
        file_namespace(&tree, SAMPLE).as_deref(),
        Some("App.Services")
    );
}

#[test]
fn a_class_name_is_written_as_php_resolves_it() {
    let source = r#"<?php
namespace Acme\Tests;

use Acme\Node;
use Acme\Support\Arr as A;

class EchoTest extends TestCase
{
    public function testIt(): void
    {
        new Node\Stmt\Echo_([]);
        Node\Stmt\Echo_::make();
        new \Acme\Node\Stmt\Echo_([]);
        new Helper();
        Helper::norm(1);
        A::first([]);
        new \InvalidArgumentException();
        new self();
        new static();
        \Acme\Support\dump(1);
        strlen('x');
    }
}
"#;
    let (_, _, calls) = facts(source);
    let written: Vec<&str> = calls.iter().map(|c| c.callee.as_str()).collect();
    assert_eq!(
        written,
        [
            "new Acme.Node.Stmt.Echo_",
            "Acme.Node.Stmt.Echo_.make",
            "new Acme.Node.Stmt.Echo_",
            "new Acme.Tests.Helper",
            "Acme.Tests.Helper.norm",
            "Acme.Support.Arr.first",
            "new InvalidArgumentException",
            "new EchoTest",
            "new EchoTest",
            "Acme.Support.dump",
            "strlen",
        ]
    );
}

#[test]
fn an_instanceof_test_types_its_variable_inside_the_block() {
    let source = r#"<?php
function dump($node) {
    if ($node instanceof Node\Expr) {
        return $node->getType();
    }
    return null;
}
"#;
    let tree = parse(source);
    let parents = crate::parser::parents::Parents::install(&tree);
    let typed = collect_typed_names(&tree, source);
    drop(parents);
    assert_eq!(typed, [(3, 5, "node".to_string(), "Expr".to_string())]);
}

#[test]
fn an_untyped_function_returns_the_class_every_return_builds() {
    let built = |body: &str| {
        let source = format!("<?php\nclass B {{ function f() {{ {body} }} }}\n");
        let tree = parse(&source);
        let mut found = None;
        crate::parser::walk_tree(tree.root_node(), &mut |n| {
            if n.kind() == "method_declaration" {
                found = what_every_return_builds(n, &source);
            }
        });
        found
    };
    assert_eq!(
        built("return new Builder\\Use_($x);").as_deref(),
        Some("Use_")
    );
    assert_eq!(
        built("if ($a) { return $this; } return new static();").as_deref(),
        Some("self")
    );
    assert_eq!(
        built("if ($a) { return new A(); } return new B();"),
        None,
        "two classes"
    );
    assert_eq!(built("return $x;"), None, "a value it did not build");
    assert_eq!(
        built("$f = function () { return 1; }; return new A();").as_deref(),
        Some("A"),
        "a nested function returns for itself"
    );
}

#[test]
fn a_method_of_an_anonymous_class_returns_no_class_by_name() {
    let source = "<?php\nnamespace P;\nclass Outer {\n    public function make() {\n        return new class { public function with(): static { return $this; } };\n    }\n    public function own(): static { return $this; }\n}\n";
    let tree = parse(source);
    let parents = crate::parser::parents::Parents::install(&tree);
    let returns = collect_whole_returns(&tree, source);
    drop(parents);
    assert!(
        !returns.iter().any(|(_, name, _)| name == "with"),
        "{returns:?}"
    );
    assert!(returns
        .iter()
        .any(|(_, name, whole)| name == "own" && whole == "P.Outer"));
}
