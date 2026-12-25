# The depot — every edge between two elements, labelled by hand

Go, written to exercise what Go adds: an import of a package of the same
module, an aliased import, a dot import, a blank import, embedding, a
composite literal's method, a method called on an interface, and a function
value handed to another layer. It builds (`go build ./...`, `go vet ./...`);
`go list` gives the imports between packages and x/tools `callgraph
-algo=static` the calls, both as the labels say. Labelled by reading the
source, before `muundo architecture` ran on it.

Elements (`depot.json`): `web`, `service` with its component `store`,
`batch`, `common`, `cmd`, the database `db`, the external `sqldb` (the
`database/sql` package).

## Rules and what crosses them

| Rule | Edge | File:line |
|---|---|---|
| web → store, forbidden | import `example.com/depot/service/store`, and `store.OrderStore{}.All()` | `web/admin.go`, `:7` |
| | `store.Count()` | `web/admin.go:12` |
| | aliased import `st`, and `st.Count()` | `web/alias.go`, `:7` |
| | dot import, and a bare `Count()` | `web/dot.go`, `:7` |
| | blank import | `web/blank.go` |
| | embedding `store.OrderStore` | `web/legacy.go` (line 6), through its import |
| | possible: `s.All()` on an interface value | `web/loose.go:5` |
| * → db, except store | table `users` | `web/users.go:5` |
| * → sqldb, except store | import `database/sql` | `batch/job.go` |
| batch → web, forbidden | import `example.com/depot/web`, and `web.Title()` | `batch/job.go`, `:15` |

## Edges no forbidding relationship decides

| From → to | Edges | Decided by |
|---|---|---|
| web → service | import, `service.List()` (`web/page.go:19`) | `web -> service`, allowed |
| store → db | table `orders` (`service/store/store.go:13`) | the database rule's `except` |
| store → sqldb | import `database/sql` | the connection rule's `except` |
| web → common | import, `common.Money` (`web/page.go:24`) | none: unruled |
| cmd → batch, cmd → web | imports, `batch.Run` (`cmd/depot/main.go:10`) | none: unruled |

## What must NOT be an edge

- `done()` in `batch/job.go:20` runs `web.OnDone`, which `cmd` handed it: the
  source dependency is cmd → web.

## Once not proven

Two edges above are real — `callgraph` binds both — and until 2026-10-17
muundo listed them as `possible`. Both are proven now, and the test requires
them:

- `store.OrderStore{}.All()` in `web/admin.go:7`: the composite literal
  writes the receiver's type, `OrderStore` of the package `store` is imported
  as.
- `Count()` in `web/dot.go:7`, through a dot import: the exported `Count` of
  the package the file imports with `.`.
