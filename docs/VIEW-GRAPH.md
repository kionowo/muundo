# Explore the code graph

Since Muundo 0.2.0, you can navigate the computed code graph directly in a
browser. Muundo computes the graph; [Elili](https://github.com/kionowo/elili),
the embedded Apache-2.0 viewer, displays it. No build or execution of the
analysed code is required.

## Try it now

[Open Elili's interactive code graph](https://muundo.dev/demos/elili-924f246e.html).
This is a real Muundo 0.2.0 HTML export of the public
[Elili source at commit 924f246e](https://github.com/kionowo/elili/tree/924f246ede94fc2bcdb9dc476b7623de751008f2),
not a hand-drawn example.

![Entity-level view of Elili's view.ts, showing connections around the mount function](assets/elili-924f246e-entities.png)

1. Start at **Units**. Search for elili-view, select it, then choose **Open**.
2. Select view.ts from the file search results and choose **Open** again.
3. Search for an entity named mount. Select it to inspect the available
   evidence; select a line to inspect the calls it represents.
4. Use the breadcrumb or Backspace to return to a higher level. Toggle
   linked nodes and group colouring to narrow the view.

The analysis had no skipped files or partial analysis stages. The exported
view is still bounded: it draws 569 out of 600 internally resolved calls;
31 are omitted by the entity limit. External, unresolved and undetermined
calls are not drawn. The notice in the viewer describes its omissions.
This distinction matters: an omitted edge is not evidence that no call exists.

## Visualise your own project

Install the CLI (see [Getting started](GETTING-STARTED.md)), then from your project:

~~~sh
muundo --version
muundo view --root .
~~~

The command serves the graph on the loopback address (127.0.0.1) and tries to
open your browser. The random token in the URL is required. Press Ctrl-C to
stop the server. The browser needs WebGL 2.

To save a single self-contained HTML page that requires no server or network:

~~~sh
muundo view --root . --out view.html
~~~

Open view.html in a browser. The export contains source excerpts and
structural evidence, so only share it as you would the original source.
For a large tree, the served graph loads entities by unit on demand; the
HTML export is constrained by the whole-tree display budget.

## Reproduce the Elili example

Use the [Muundo 0.2.0 release](https://github.com/kionowo/muundo/releases/tag/v0.2.0)
and the exact public commit:

~~~sh
git clone https://github.com/kionowo/elili.git
git -C elili checkout --detach 924f246ede94fc2bcdb9dc476b7623de751008f2
muundo view --root elili --out elili.html
~~~

The example on muundo.dev was generated from a clean Git archive of that
commit. Its graph is a static observation, not a proof of runtime behaviour
or a substitute for report verification. For all options, graph budgets,
local-server access restrictions and evidence semantics, see
[the view command reference](REFERENCE.md#muundo-view).
