# The library — every edge between two elements, labelled by hand

Java, written to exercise what Java adds: a name written out in full with no
import, a wildcard import, a static import, inheritance, a cast, and a method
reference handed to another layer. Labelled by reading the source, before
`muundo architecture` ran on it. `jdeps`, reading the compiled classes, is
the second witness.

Elements (`ARCHITECTURE.md`, Mermaid C4 in Markdown): `web`, `service` with
its component `store`, `batch`, `common`, the database `db`, the external
system `jdbc` (the `java.sql` package). Paths are under
`src/main/java/com/lib/`.

## Rules and what crosses them

| Rule | Edge | File:line |
|---|---|---|
| web → store, forbidden | import, and `new BookStore().all()` | `web/Admin.java`, `:8` |
| | a call written with the full name, no import | `web/Report.java:6` |
| | wildcard import `com.lib.service.store.*`, and `BookStore.count()` | `web/Audit.java`, `:8` |
| | static import of `count`, and `count()` | `web/Search.java`, `:8` |
| | `extends com.lib.service.store.BookStore` | `web/LegacyStore.java` (line 4) |
| | `((com.lib.service.store.BookStore) o).all()` | `web/Cast.java:6` |
| web → db, forbidden | table `users` | `web/Users.java:6` |
| batch → jdbc, forbidden | import `java.sql.Connection` | `batch/Job.java` |
| batch → web, forbidden | import, and `new Page().title()` | `batch/Job.java`, `:12` |

## Edges no forbidding relationship decides

| From → to | Edges | Decided by |
|---|---|---|
| web → service | import, `new Catalog().list()` (`web/Page.java:15`) | `Rel(web, service)`, allowed |
| store → db | table `books` (`service/store/BookStore.java:10`) | `Rel(store, db)`, allowed |
| store → jdbc | import `java.sql.Connection` | `Rel(store, jdbc)`, allowed |
| web → common | import, `Fmt.money` (`web/Page.java:19`) | none: unruled |
| web → batch | import, `Job.run` (`web/Schedule.java:8`) | none: unruled |

## What must NOT be an edge

- `done.run()` in `batch/Job.java:16` runs `Page::onDone`, which
  `web/Schedule.java` handed it: the source dependency is web → batch.
- Everything inside `service`: `Catalog` using its own `store`.
