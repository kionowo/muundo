# Explore the code graph

Since Muundo 0.2.0, you can navigate the computed code graph directly in a
browser. Muundo computes the graph; [Elili](https://github.com/kionowo/elili),
the embedded Apache-2.0 viewer, displays it. No build or execution of the
analysed code is required.

## Try it now

[Open Muundo's interactive code graph](https://muundo.dev/demos/muundo-rust-v0.2.0.html).
This is a real Muundo 0.2.0 HTML export of its own public Rust source,
at [v0.2.0, commit 6247ce31](https://github.com/kionowo/muundo/tree/6247ce3139163464615b4a0a97dbc5fdd879e11a),
not a hand-drawn example.

![Muundo's call graph focused on resolve_call_edges in analyzer.rs, with selected outgoing links, source location and excerpt](assets/muundo-rust-v0.2.0-function.png)

1. Start at **Units**. Search for muundo-core, select it, then choose **Open**.
2. Select **Colour by group** to see groups of files. Select analyzer.rs
   from the file search results and choose **Open** again.
3. Search for resolve_call_edges. Select it to inspect source location,
   excerpt and available call evidence; select a line to inspect its calls.
4. Use the breadcrumb or Backspace to return to a higher level. Toggle
   linked nodes and group colouring to narrow the view.

The analysis of Rust sources completed without skipped files or partial
analysis stages: 319 file nodes, 633 aggregated file-level call links and
22,500 internally resolved calls. The exported entity view is still
bounded: it draws 3,221 of those calls (3,500-entity limit); 19,279 are
omitted by that limit. External, unresolved and undetermined calls are not
drawn. The notice in the viewer describes its omissions. An omitted edge
is not evidence that no call exists.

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

## Reproduce the Muundo self-graph

Use the [Muundo 0.2.0 release](https://github.com/kionowo/muundo/releases/tag/v0.2.0)
and the exact public commit. In a POSIX shell:

~~~sh
git clone --branch v0.2.0 --depth 1 https://github.com/kionowo/muundo.git muundo-source
mkdir muundo-public
git -C muundo-source archive 6247ce3139163464615b4a0a97dbc5fdd879e11a | tar -xf - -C muundo-public

MUUNDO_GRAPH_MAX_ENTITIES=3500 MUUNDO_GRAPH_MAX_CALLS=10000 \
  muundo view --root muundo-public --languages rust --out muundo-rust.html
~~~

This is the scope and the display budget of the published example. The
restriction to Rust avoids including generated C grammar parsers and
non-Rust SDK or test-fixture sources. Its graph is a static observation,
not proof of runtime behaviour or a substitute for report verification.
For all options, graph budgets, local-server access restrictions and evidence
semantics, see [the view command reference](REFERENCE.md#muundo-view).
