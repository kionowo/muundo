//! What a decorator factory hands back, and what the function it decorates
//! becomes.
//!
//! Measured against click's own test suite, run (`scripts/corpus_python.py`):
//! `@click.command()` CALLS `command` and then the function it returns, and
//! `@cli.command()` reaches `Group.command` because `@click.group()` made
//! `cli` a `Group`. Read, the three rules below took click from 71.0 % of its
//! in-tree calls placed to 90.3 %.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-python-decorator-factory-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// A tree of files, analysed.
fn analysed(files: &[(&str, &str)]) -> muundo_core::models::AnalysisReport {
    let dir = scratch();
    for (path, body) in files {
        let at = dir.join(path);
        std::fs::create_dir_all(at.parent().expect("a parent")).expect("dir");
        std::fs::write(at, body).expect("write");
    }
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
}

/// Every callee muundo named on one line of one file.
fn at(report: &muundo_core::models::AnalysisReport, file: &str, line: u32) -> Vec<String> {
    let mut found: Vec<String> = report
        .call_edges
        .iter()
        .filter(|e| e.file_path == file && e.line_number == line)
        .map(|e| format!("{} [{:?}]", e.callee, e.resolution))
        .collect();
    found.sort();
    found
}

const FACTORIES: &str = "\
import typing as t


class Command:
    def main(self):
        return 1


class Group(Command):
    def command(self, *args) -> t.Callable[[t.Callable[..., t.Any]], Command] | Command:
        def decorator(f):
            return Command()

        return decorator


GrpType = t.TypeVar(\"GrpType\", bound=Group)


def group(name=None, cls=None) -> Group | t.Callable[[t.Callable[..., t.Any]], Group | GrpType]:
    def decorator(f):
        return Group()

    return decorator


def option(*names, **attrs):
    def decorator(f):
        return f

    return decorator


class File:
    def __init__(self, mode):
        self.mode = mode
";

/// `@option(…)` calls `option`, then the `decorator` it returns — its own,
/// though `group` and `Group.command` each declare one of that name too — and
/// it does so when the arguments hold a call of their own.
#[test]
fn applying_a_factory_calls_the_function_it_declares_and_returns() {
    let report = analysed(&[
        ("pkg/__init__.py", ""),
        ("pkg/core.py", FACTORIES),
        (
            "pkg/use.py",
            "from pkg.core import option, File\n\n\n@option(\"--in\", type=File(\"rb\"))\ndef run(path):\n    return path\n",
        ),
    ]);
    assert_eq!(
        at(&report, "pkg/use.py", 4),
        [
            "pkg/core.py::File [Some(InTree)]",
            "pkg/core.py::option [Some(InTree)]",
            "pkg/core.py::option::decorator [Some(InTree)]",
        ],
    );
}

/// `@group()` makes `cli` what `group`'s annotation says applying its result
/// returns — a `Group`, the `TypeVar` read as its bound — so `@cli.command()`
/// reaches `Group.command` and the `decorator` that one returns.
#[test]
fn a_function_decorated_by_a_factory_holds_what_the_annotation_returns() {
    let report = analysed(&[
        ("pkg/__init__.py", ""),
        ("pkg/core.py", FACTORIES),
        (
            "pkg/use.py",
            "from pkg.core import group\n\n\ndef test():\n    @group()\n    def cli():\n        pass\n\n    @cli.command()\n    def sub():\n        pass\n\n    cli.main()\n",
        ),
    ]);
    assert_eq!(
        at(&report, "pkg/use.py", 9),
        [
            "pkg/core.py::Group::command [Some(InTree)]",
            "pkg/core.py::Group::command::decorator [Some(InTree)]",
        ],
    );
    assert_eq!(
        at(&report, "pkg/use.py", 13),
        ["pkg/core.py::Command::main [Some(InTree)]"],
    );
}
