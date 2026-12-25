# The reference shop — every edge between two elements, labelled by hand

Written by reading the source, before `muundo architecture` was run on it.
`an_architecture_checked_against_its_labels.rs` compares the verdict with this
list exactly: an edge muundo misses, or one it adds, fails the test.

Elements (`shop.toml`, and the same model in `shop.dsl`): `web`, `api` with
its components `store` and `billing`, `worker`, `shared`, the database `db`
(every table), the external system `stripe` (module `stripe`).

## Rules and what crosses them

| Rule | Verdict | Edge | File:line |
|---|---|---|---|
| `web-goes-through-the-api` (web → store) | violated | import, lazy | `shop/web/pages.py:24` |
| | | call `load_orders` | `shop/web/pages.py:26` |
| | | import, aliased (`as store`) | `shop/web/admin.py:2` |
| | | call `store.load_orders` | `shop/web/admin.py:6` |
| | possible | `repo.save_order` on an untyped parameter; `store` declares `save_order` | `shop/web/pages.py:30` |
| `only-the-store-touches-the-database` (* → db, except store) | violated | table `users` | `shop/web/admin.py:10` |
| `only-billing-pays` (* → stripe, except billing) | violated | import `stripe` | `shop/worker/jobs.py:2` |
| `the-worker-does-not-render` (worker → web) | violated | import `shop.web.pages` | `shop/worker/jobs.py:4` |
| | | call `render_title` | `shop/worker/jobs.py:12` |

## Edges no forbidding rule decides

| From → to | Edges | Decided by |
|---|---|---|
| web → api | route `GET /api/orders` (`shop/web/pages.py:16`) | `web -> api`, allowed, with `api` serving `/api/**` |
| store → db | tables `orders` (`shop/api/store/orders.py:5`, `:9`) | the `except` of the database rule |
| billing → stripe | import `stripe` (`shop/api/billing/pay.py`) | the `except` of the payment rule |
| web → shared | import, and call `money` (`shop/web/pages.py:20`) | none: unruled, 2 edges |
| web → worker | import, and call `run` (`shop/web/schedule.py:7`) | none: unruled, 2 edges |

## What must NOT be an edge

- `on_done()` in `shop/worker/jobs.py:16` reaches `web.pages.notify`, which
  `web/schedule.py` handed it: the source dependency is web → worker, and the
  rule worker → web must not count it.
- `stripe.Charge.create` and `stripe.Refund.create`: calls that leave the
  tree. The dependency on `stripe` is the import.
- The routes `api/routes.py` declares: `api` serves them itself.
- Everything inside `api`: `routes.py` calling its own `store` and `billing`.

`shop/__init__.py` is in no element: one unassigned file.
