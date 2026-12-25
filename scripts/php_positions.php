<?php
// Where each function a run called was declared, and what each method
// overrides: what an Xdebug trace names a callee by, turned into a position.
//
// Used two ways by `php_runtime_calls.py`:
//
// * loaded before the program (`auto_prepend_file`), it does nothing until the
//   program ends, then writes what the program declared, eval'd code included;
// * run on its own once the program has ended, with MUUNDO_PHP_RESOLVE naming
//   a JSON list of class and function names, it loads the project's Composer
//   autoloader and writes what those names declare. That covers a class only
//   a test run in a process of its own loaded: PHPUnit starts that process
//   without `auto_prepend_file`.
//
// Either way it writes one JSON file, named after the process, holding:
//
//   positions  "class::method" or "function", lowercased (PHP names are
//              case-insensitive) -> [file, start line]; the file is
//              "<generated>" for code written at run time by `eval`, a mock
//   overrides  the same key -> the [file, start line] of every method of that
//              name an ancestor class or interface declares, and of every
//              ABSTRACT method of that name a trait the class uses declares
//   constructs the key of a constructor -> the [file, start line, short name]
//              of every class that runs it without declaring one: `new
//              Standard()` runs the constructor `Standard` inherits, and
//              names `Standard`; `new Token()` runs PHP's `PhpToken`'s
//
// Only what PHP code declared is written: a class of PHP or of an extension
// has no file. Its own names live in a namespace no program uses.

namespace Muundo\Trace;

use ReflectionClass;
use ReflectionFunction;
use ReflectionFunctionAbstract;
use ReflectionMethod;

if (getenv('MUUNDO_PHP_RESOLVE')) {
    resolve(getenv('MUUNDO_PHP_RESOLVE'), getenv('MUUNDO_PHP_POSITIONS'));
} else {
    register_shutdown_function(static function (): void {
        // What this function calls is not the program's: the trace stops first.
        if (\function_exists('xdebug_stop_trace') && \xdebug_get_tracefile_name() !== false) {
            \xdebug_stop_trace();
        }
        $out = getenv('MUUNDO_PHP_POSITIONS');
        if ($out === false || $out === '') {
            return;
        }
        $tables = ['positions' => [], 'overrides' => [], 'constructs' => []];
        $types = array_merge(get_declared_classes(), get_declared_interfaces(), get_declared_traits());
        foreach ($types as $name) {
            describe_class(new ReflectionClass($name), $tables);
        }
        foreach (get_defined_functions()['user'] as $name) {
            describe_function(new ReflectionFunction($name), $tables);
        }
        write($out, $tables);
    });
}

/** Load the autoloader, then describe every name of `$list` it can load. */
function resolve(string $list, string $out): void
{
    $autoload = getcwd() . '/vendor/autoload.php';
    if (is_file($autoload)) {
        require $autoload;
    }
    $tables = ['positions' => [], 'overrides' => [], 'constructs' => []];
    foreach (json_decode((string) file_get_contents($list), true) as $name) {
        try {
            if (class_exists($name) || interface_exists($name) || trait_exists($name)) {
                describe_class(new ReflectionClass($name), $tables);
            } elseif (function_exists($name)) {
                describe_function(new ReflectionFunction($name), $tables);
            }
        } catch (\Throwable $e) {
            // A class whose file does not load is a class this cannot place.
        }
    }
    write($out, $tables);
}

/** Write the tables beside the trace, under this process's number. */
function write(string $out, array $tables): void
{
    file_put_contents($out . '.' . getmypid() . '.json', json_encode($tables));
}

/** The methods `$class` declares itself, and its inherited constructor. */
function describe_class(ReflectionClass $class, array &$tables): void
{
    if (!$class->isUserDefined() || $class->getFileName() === false) {
        return;
    }
    $constructor = $class->getConstructor();
    if ($constructor !== null && $constructor->getDeclaringClass()->getName() !== $class->getName()) {
        $key = strtolower($constructor->getDeclaringClass()->getName() . '::__construct');
        $tables['constructs'][$key][] = [$class->getFileName(), $class->getStartLine(), $class->getShortName()];
    }
    foreach ($class->getMethods() as $method) {
        if ($method->getDeclaringClass()->getName() !== $class->getName()) {
            continue;
        }
        $key = strtolower(traced_name($class) . '::' . $method->getName());
        // A trait's method is declared by the class that uses it, and
        // written in the trait's file: that file is where it is.
        $tables['positions'][$key] = position($method);
        $below = overridden($class, $method);
        if ($below !== []) {
            $tables['overrides'][$key] = $below;
        }
    }
}

/**
 * Where every declaration `$method` stands for is: the method of that name
 * each ancestor declares, and each ABSTRACT one a trait of the class asks for.
 *
 * A trait's abstract method is implemented by the class that uses it, as an
 * interface's is: ramsey-uuid's `SerializableFieldsTrait` writes
 * `$this->__construct($data)` against its own `abstract __construct`, and the
 * run starts `Guid\Fields::__construct`. Reflection says the trait asks for
 * it; nothing is read off the source.
 */
function overridden(ReflectionClass $class, ReflectionMethod $method): array
{
    $name = $method->getName();
    $below = [];
    foreach (ancestors($class) as $ancestor) {
        if ($ancestor->hasMethod($name) && $ancestor->getMethod($name)->getFileName() !== false) {
            $below[] = position($ancestor->getMethod($name));
        }
    }
    foreach (traits_of($class) as $trait) {
        if ($trait->hasMethod($name) && $trait->getMethod($name)->isAbstract()) {
            $other = position($trait->getMethod($name));
            if (!in_array($other, $below, true)) {
                $below[] = $other;
            }
        }
    }
    return $below;
}

/** Every trait `$class` and its parents use, and the traits those use. */
function traits_of(ReflectionClass $class): array
{
    $found = [];
    $pending = [];
    for ($c = $class; $c !== false; $c = $c->getParentClass()) {
        $pending = array_merge($pending, array_values($c->getTraits()));
    }
    while ($pending !== []) {
        $trait = array_shift($pending);
        if (!isset($found[$trait->getName()])) {
            $found[$trait->getName()] = $trait;
            $pending = array_merge($pending, array_values($trait->getTraits()));
        }
    }
    return array_values($found);
}

/** A function the program declared. */
function describe_function(ReflectionFunction $function, array &$tables): void
{
    $tables['positions'][strtolower($function->getName())] = position($function);
}

/** Where a function starts: its file and line, or `<generated>` for eval'd code. */
function position(ReflectionFunctionAbstract $function): array
{
    $file = (string) $function->getFileName();
    if (str_contains($file, "eval()'d code")) {
        return ['<generated>', 0];
    }
    return [$file, $function->getStartLine()];
}

/**
 * The name the trace gives `$class`: its own, or for an anonymous class
 * `{anonymous-class:<file>:<first line>-<last line>}`.
 */
function traced_name(ReflectionClass $class): string
{
    if (!$class->isAnonymous()) {
        return $class->getName();
    }
    return '{anonymous-class:' . $class->getFileName() . ':' . $class->getStartLine() . '-'
        . $class->getEndLine() . '}';
}

/** The parent classes and the interfaces of `$class`, nearest first. */
function ancestors(ReflectionClass $class): array
{
    $found = [];
    for ($parent = $class->getParentClass(); $parent !== false; $parent = $parent->getParentClass()) {
        $found[] = $parent;
    }
    foreach ($class->getInterfaces() as $interface) {
        $found[] = $interface;
    }
    return $found;
}
