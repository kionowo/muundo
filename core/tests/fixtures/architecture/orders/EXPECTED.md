# The orders service — every edge between two elements, labelled by hand

C#, written to exercise what C# adds: a `using` of a namespace, `using
static`, a `using` alias, a name written out in full, inheritance and an
interface, an extension method, `dynamic`, a partial class split over two
files, and a method group handed to another layer. It compiles
(`dotnet build`, `Orders.csproj`); Roslyn's semantic model, through
`scripts/csharp_callgraph`, is the second witness for the calls. Labelled by
reading the source, before `muundo architecture` ran on it.

Elements (`orders.yaml`): `web`, `service` with its component `store`,
`batch`, `common`, the database `db`, the external system `ado` (the
`System.Data` namespace). Paths are under `src/`.

## Rules and what crosses them

| Rule | Edge | File:line |
|---|---|---|
| web → store, forbidden | `using Shop.Service.Store`, and `new OrderStore().All()` | `Web/Admin.cs`, `:10` |
| | a call written with the full name, no using | `Web/Report.cs:8` |
| | `using static …OrderStore`, and `Count()` | `Web/Search.cs`, `:10` |
| | `using Store = …OrderStore`, and `Store.Count()` | `Web/Alias.cs`, `:10` |
| | `: Shop.Service.Store.OrderStore` | `Web/Legacy.cs:4` |
| | `using Shop.Service.Store`, and `: IOrderStore` | `Web/Fake.cs`, `:6` |
| | `using Shop.Service.Store`, and the extension `order.Total()` | `Web/Totals.cs`, `:10` |
| | possible: `store.All()` on a `dynamic` parameter | `Web/Loose.cs:8` |
| * → db, except store | table `users` | `Web/Users.cs:8` |
| * → ado, except store | `using System.Data` | `Batch/Job.cs` |
| batch → web, forbidden | `using Shop.Web`, and `new Page().Title()` | `Batch/Job.cs`, `:14` |

## Edges no forbidding relationship decides

| From → to | Edges | Decided by |
|---|---|---|
| web → service | `using Shop.Service`, `new Catalog().List()` (`Web/Page.cs:13`) | `web -> service`, allowed |
| store → db | table `orders` (`Service/Store/OrderStore.cs:12`) | the database rule's `except` |
| store → ado | `using System.Data` | the connection rule's `except` |
| web → common | `using Shop.Common`, `Fmt.Money` (`Web/Page.cs:15`) | none: unruled |
| web → batch | `using Shop.Batch`, `Job.Run` (`Web/Schedule.cs:10`) | none: unruled |

## What must NOT be an edge

- `done()` in `Batch/Job.cs:19` runs `Page.OnDone`, which `Web/Schedule.cs`
  handed it: the source dependency is web → batch.
- `Title()` in `Web/Page.Footer.cs`: the other half of `Page`, inside `web`.

## Once not proven

Two edges above are real — Roslyn binds both — and until 2026-10-17 muundo
listed them as `possible`. Both are proven now, and the test requires them:

- `order.Total()` in `Web/Totals.cs:10`, the extension method: `Order` is a
  type this tree declares whole, with no `Total` of its own, so the call can
  only be the extension `OrderExtensions.Total(this Order)`, whose namespace
  the file imports. (`Report.Total()` elsewhere is no candidate: it is no
  extension.)
- `new Page().Title()` in `Batch/Job.cs:14`: `Page` is a `partial class`
  written in two files — one type, whose construction reaches it and whose
  `Title` is the call. `Footer()` calling `Title()` from the other half is the
  same type's member too.
