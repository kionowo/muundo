#!/usr/bin/env python3
"""What the PHP recorder's helper writes down, read off PHP's own reflection.

`php_positions.php` turns the names an Xdebug trace gives into positions,
and says which declarations a method that ran stands for. These cases run
it on a tree of a few lines — no Xdebug needed, only `php` — and pin:

* a trait's ABSTRACT method is among the declarations its implementation
  stands for (ramsey-uuid's `SerializableFieldsTrait::__construct`);
* a class that inherits a constructor is filed under that constructor
  (`new DegradedTimeConverter` runs `BigNumberTimeConverter::__construct`);
* the helper reaches a process the run starts itself, as PHPUnit starts
  one for a `@runInSeparateProcess` test.

Run: python3 scripts/test_php_recorder.py   (skipped where `php` is absent)
"""
import glob
import json
import os
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import php_runtime_calls as recorder  # noqa: E402  (the path is set just above)

CLASSES = """<?php
trait SerializableFieldsTrait { abstract public function __construct(string $b);
    public function load($d) { $this->__construct($d); } }
trait Nil { public function isNil(): bool { return true; } }
trait Version { abstract public function isNil(): bool; }
class Fields { use SerializableFieldsTrait, Nil, Version;
    public function __construct(private string $b) {} }
class Big { public function __construct() {} }
class Degraded extends Big {}
"""


def a_tree():
    """A directory holding the classes, the helper, and a script per process."""
    tree = tempfile.mkdtemp()
    with open(os.path.join(tree, "classes.php"), "w", encoding="utf-8") as handle:
        handle.write(CLASSES)
    shutil.copy(os.path.join(HERE, "php_positions.php"), os.path.join(tree, "helper.php"))
    with open(os.path.join(tree, "child.php"), "w", encoding="utf-8") as handle:
        handle.write("<?php require __DIR__ . '/classes.php'; new Degraded();\n")
    with open(os.path.join(tree, "parent.php"), "w", encoding="utf-8") as handle:
        handle.write("<?php passthru(PHP_BINARY . ' ' . __DIR__ . '/child.php');\n")
    return tree


def tables(tree):
    """Every process's tables, merged as the recorder merges them."""
    return recorder.declared(tree)


def ran(tree, script):
    """Run one script the way `traced` runs the program: the helper through
    the ini, in that process and in every one it starts."""
    env = dict(os.environ, MUUNDO_PHP_POSITIONS=os.path.join(tree, "positions"),
               PHP_INI_SCAN_DIR=recorder.helper_in_every_process(tree, os.path.join(tree, "helper.php")))
    subprocess.run(["php", "-d", "xdebug.mode=off", os.path.join(tree, script)], cwd=tree,
                   env=env, check=True, capture_output=True)


def a_trait_abstract_is_what_its_implementation_stands_for(found, tree):
    """`Fields::__construct` stands for `SerializableFieldsTrait`'s abstract one, and the
    `isNil` that `Nil` brings in for `Version`'s abstract one."""
    classes = os.path.join(tree, "classes.php")
    assert [classes, 2] in found["overrides"]["fields::__construct"], found["overrides"]
    assert [classes, 5] in found["overrides"]["fields::isnil"], found["overrides"]


def an_inherited_constructor_is_filed_with_its_class(found, tree):
    """`new Degraded` runs `Big::__construct`, and says it builds `Degraded`."""
    assert [os.path.join(tree, "classes.php"), 9, "Degraded"] in found["constructs"]["big::__construct"]


def only_the_class_the_line_names_is_another_spelling():
    """`throw new RandomSourceException(…)` runs `RuntimeException`'s
    constructor, which `NameException` inherits too: only the class the
    `new` names is the call. Needs no `php`: the tables are given."""
    root = tempfile.mkdtemp()
    known = {"positions": {}, "overrides": {}, "constructs": {"runtimeexception::__construct": [
        [os.path.join(root, "src/RandomSourceException.php"), 25, "RandomSourceException"],
        [os.path.join(root, "src/NameException.php"), 22, "NameException"]]}}
    run = recorder.Recorder(root, known)
    os.makedirs(os.path.join(root, "src"))
    with open(os.path.join(root, "src/Gen.php"), "w", encoding="utf-8") as handle:
        handle.write("<?php\nthrow new RandomSourceException($e->getMessage());\n")
    run.note("src/Gen.php", 2, "RuntimeException->__construct", False, True)
    assert run.found["written"][("src/Gen.php", 2)] == {("src/RandomSourceException.php", 25)}
    assert run.overrides[("src/Gen.php", 2)] == {
        ("src/RandomSourceException.php", 25): [("src/RandomSourceException.php", 25)]}
    shutil.rmtree(root, ignore_errors=True)


def main():
    """Run every case, or say why none ran."""
    only_the_class_the_line_names_is_another_spelling()
    print("ok  only_the_class_the_line_names_is_another_spelling")
    if shutil.which("php") is None:
        print("skipped: no php")
        return
    tree = a_tree()
    try:
        ran(tree, "parent.php")
        assert len(glob.glob(os.path.join(tree, "positions.*.json"))) == 2, \
            "the child process wrote nothing: the helper did not reach it"
        found = tables(tree)
        for check in (a_trait_abstract_is_what_its_implementation_stands_for,
                      an_inherited_constructor_is_filed_with_its_class):
            check(found, tree)
            print(f"ok  {check.__name__}")
        print("ok  the_helper_reaches_a_process_the_run_starts")
    finally:
        shutil.rmtree(tree, ignore_errors=True)


if __name__ == "__main__":
    main()
