# The notes app — every edge between two elements, labelled by hand

TypeScript, written to exercise what TypeScript adds: a barrel that
re-exports the repository, a `tsconfig.json` path alias (`@repo/*`), a
namespace import, a type-only import, a dynamic `import()`, and a callback.
Labelled by reading the source, before `muundo architecture` ran on it.

Elements (`notes.puml`, C4-PlantUML): `ui`, `api` with its components `repo`
and `billing`, `jobs`, `lib`, the database `db`, the external system
`stripe`.

## Rules and what crosses them

| Rule | Edge | File:line |
|---|---|---|
| ui → repo, forbidden | call `listNotes`, imported from the API's barrel | `src/ui/page.ts:20` |
| | namespace import `* as repo` | `src/ui/admin.ts` |
| | call `repo.deleteNote` | `src/ui/admin.ts:5` |
| | type-only import of `NoteStore` | `src/ui/types.ts` |
| | dynamic `import()` | `src/ui/lazy.ts` (line 3) |
| | call `m.listNotes` on the module it loaded | `src/ui/lazy.ts:4` |
| | possible: `store.all()` on a parameter typed `any`; `repo` declares `all` | `src/ui/untyped.ts:3` |
| ui → db, forbidden | table `users` | `src/ui/admin.ts:9` |
| jobs → stripe, forbidden | import `stripe` | `src/jobs/cleanup.ts` |
| jobs → ui, forbidden | import `../ui/page` | `src/jobs/cleanup.ts` |
| | call `renderTitle` | `src/jobs/cleanup.ts:15` |

Every other forbidding relationship holds.

## Edges no forbidding relationship decides

| From → to | Edges | Decided by |
|---|---|---|
| ui → api | import of the barrel `../api` (`src/ui/page.ts`); route `/api/notes` (`src/ui/page.ts:12`) | `Rel(ui, api)`, allowed |
| repo → db | tables `notes` (`src/api/repo/notes.ts:3`, `:7`) | `Rel(repo, db)`, allowed |
| billing → stripe | import `stripe` (`src/api/billing/pay.ts`) | `Rel(billing, stripe)`, allowed |
| ui → lib | import, call `formatDate` (`src/ui/page.ts:16`) | none: 2 unruled |
| ui → jobs | import, call `runLater` (`src/ui/schedule.ts:6`) | none: 2 unruled |
| jobs → repo | import through `@repo/notes`, call `deleteNote` (`src/jobs/cleanup.ts:11`) | none: 2 unruled |

## What must NOT be an edge

- `cb()` in `src/jobs/cleanup.ts:19` reaches `ui/page.ts`'s `onDone`, which
  `ui/schedule.ts` handed it: the source dependency is ui → jobs.
- `new Stripe(…).charges.create`, `…refunds.create`: they leave the tree.
- The routes `api/server.ts` declares; everything inside `api`.
