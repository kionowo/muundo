//! What a Python value is, read off what the source writes about it, where a
//! call on it reached nothing before.
//!
//! * `*names` is a `tuple` and `**values` a `dict`, whatever the annotation.
//! * `if not isinstance(state, dict): return {}` — past the `if`, `state` is
//!   a `dict`, unless the block assigns it again.
//! * `for table in _TABLES` where the module writes `_TABLES: tuple[Table,
//!   ...]`: `table` is a `Table`.
//! * `session = app_sessionmaker()()` where `app_sessionmaker` returns
//!   `async_sessionmaker[AsyncSession]`: `session` is an `AsyncSession`.
//! * `coordinator = self._coordinator` then `coordinator.verify(…)`: the call
//!   through the field.
//! * `self._registry.registry.get(…)` where `registry` is a `@property`
//!   returning a library's type.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-python-value-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Every call muundo saw, as (callee, answer, line), for one source file
/// beside a class declaring the names a homonym could reach.
fn calls(body: &str) -> Vec<(String, String, u32)> {
    let dir = scratch();
    let write = |name: &str, text: &str| {
        let path: &Path = &dir.join(name);
        std::fs::write(path, text).expect("write");
    };
    write(
        "homonyms.py",
        "class Homonyms:\n\
         \x20   def get(self, key):\n\
         \x20       return key\n\
         \x20   def index(self, key):\n\
         \x20       return key\n\
         \x20   def create(self, bind):\n\
         \x20       return bind\n\
         \x20   def execute(self, query):\n\
         \x20       return query\n",
    );
    write("app.py", body);
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
    .call_edges
    .iter()
    .filter(|e| e.file_path == "app.py")
    .map(|e| {
        (
            e.callee.clone(),
            format!("{:?}", e.resolution),
            e.line_number,
        )
    })
    .collect()
}

/// The answer given to the one call whose callee ends with `name` on `line`.
fn answer(found: &[(String, String, u32)], line: u32, name: &str) -> String {
    let on: Vec<_> = found
        .iter()
        .filter(|(callee, _, l)| *l == line && callee.ends_with(name))
        .collect();
    assert_eq!(on.len(), 1, "one `{name}` on line {line}: {found:?}");
    on[0].1.clone()
}

#[test]
fn a_splat_parameter_is_the_container_python_builds() {
    let found = calls(
        "from typing import Any\n\
         def settings(*names: str, **values: Any):\n\
         \x20   names.index('a')\n\
         \x20   return values.get('dirs')\n",
    );
    assert_eq!(answer(&found, 3, "index"), "Some(Outside)");
    assert_eq!(answer(&found, 4, "get"), "Some(Outside)");
}

#[test]
fn a_parameter_with_a_default_is_not_a_splat() {
    // click's `echo(…, file: IO[Any] | None = None)` was read as a `dict`,
    // and every call on the stream it is given placed outside.
    let found = calls(
        "from homonyms import Homonyms
         def echo(file: Homonyms | None = None):
             return file.get('k')
",
    );
    assert_eq!(answer(&found, 3, "get"), "Some(InTree)");
}

#[test]
fn a_branch_that_leaves_narrows_what_follows() {
    let found = calls(
        "def headers(state: object, other: object, keys: list):\n\
         \x20   if not isinstance(state, dict):\n\
         \x20       return {}\n\
         \x20   state.get('t')\n\
         \x20   if other is None or not isinstance(other, dict):\n\
         \x20       return {}\n\
         \x20   other.get('t')\n\
         \x20   for key in keys:\n\
         \x20       if not isinstance(key, str):\n\
         \x20           continue\n\
         \x20       key.index('a')\n\
         \x20   return {}\n",
    );
    assert_eq!(answer(&found, 4, "get"), "Some(Outside)");
    assert_eq!(answer(&found, 7, "get"), "Some(Outside)");
    assert_eq!(answer(&found, 11, "index"), "Some(Outside)");
}

#[test]
fn a_name_assigned_again_after_the_branch_is_not_narrowed() {
    let found = calls(
        "from homonyms import Homonyms\n\
         def headers(state: object):\n\
         \x20   if not isinstance(state, dict):\n\
         \x20       return {}\n\
         \x20   state.get('t')\n\
         \x20   state = Homonyms()\n\
         \x20   return state\n",
    );
    assert_ne!(answer(&found, 5, "get"), "Some(Outside)");
}

#[test]
fn a_loop_over_a_module_tuple_takes_its_element_type() {
    let found = calls(
        "from sqlalchemy.schema import Table\n\
         _TABLES: tuple[Table, ...] = ()\n\
         def upgrade(bind):\n\
         \x20   for table in _TABLES:\n\
         \x20       table.create(bind)\n",
    );
    assert_eq!(answer(&found, 5, "create"), "Some(Outside)");
}

#[test]
fn calling_what_a_factory_returns_makes_its_type_argument() {
    let found = calls(
        "from sqlalchemy.ext.asyncio import AsyncSession, async_sessionmaker\n\
         from homonyms import Homonyms\n\
         def makers() -> async_sessionmaker[AsyncSession]:\n\
         \x20   return async_sessionmaker()\n\
         def homonym_class() -> type[Homonyms]:\n\
         \x20   return Homonyms\n\
         async def open_session():\n\
         \x20   session = makers()()\n\
         \x20   await session.execute('x')\n\
         \x20   ours = homonym_class()()\n\
         \x20   ours.execute('x')\n",
    );
    assert_eq!(answer(&found, 9, "execute"), "Some(Outside)");
    assert_eq!(answer(&found, 11, "execute"), "Some(InTree)");
}

#[test]
fn a_local_renaming_a_field_calls_through_the_field() {
    let found = calls(
        "from typing import Protocol\n\
         class Coordinator(Protocol):\n\
         \x20   async def verify(self, provider: object) -> bool: ...\n\
         class Service:\n\
         \x20   def __init__(self, coordinator: Coordinator | None = None):\n\
         \x20       self._coordinator = coordinator\n\
         \x20   async def check(self, provider):\n\
         \x20       coordinator = self._coordinator\n\
         \x20       return await coordinator.verify(provider)\n",
    );
    assert_eq!(answer(&found, 9, "verify"), "Some(InTree)");
}

#[test]
fn a_property_returning_a_library_type_is_walked_like_a_field() {
    let found = calls(
        "from acme.saas.plans import ProductPlanRegistry\n\
         class PlanRegistry:\n\
         \x20   @property\n\
         \x20   def registry(self) -> ProductPlanRegistry:\n\
         \x20       return ProductPlanRegistry()\n\
         class PlanService:\n\
         \x20   def __init__(self, registry: PlanRegistry):\n\
         \x20       self._registry = registry\n\
         \x20   def quotas(self, code):\n\
         \x20       return self._registry.registry.get(code)\n",
    );
    assert_eq!(answer(&found, 10, "get"), "Some(Outside)");
}
