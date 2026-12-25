// Where does every call in a TypeScript or JavaScript tree go?
//
// The compiler's own type checker answers: `getResolvedSignature` names the
// declaration a call reaches, with the file and line it is written on. That is
// the same key `corpus_rust.py` and `corpus_go.py` use, so no name has to be
// matched between two vocabularies.
//
// Prints one JSON object per line: {file, line, target, targetLine} where
// `target` is the declaring file, or null when the checker has no answer.
//
//   NODE_PATH=$(npm root -g) node scripts/ts_callgraph.js <tree> [ext...]

const ts = require("typescript");
const fs = require("fs");
const path = require("path");

const root = path.resolve(process.argv[2]);
// A FILE THAT DID NOT PARSE binds nothing worth reading. ArkTS is TypeScript
// plus an ArkUI body the TypeScript grammar cannot read at all, so a tree of
// `.ets` renamed to `.ts` is half files that parse and half that do not; the
// checker recovers from the second half and binds whatever it guessed. Only
// the first half is evidence.
const cleanOnly = process.argv.includes("--clean-only");
const wanted = process.argv.slice(3).filter((a) => a !== "--clean-only");
const suffixes = wanted.length ? wanted : [".ts", ".tsx", ".js", ".jsx", ".mts", ".cts"];
const skip = new Set(["node_modules", ".git", "dist", "build", "target"]);

/** Every source file under a tree, skipping the usual noise. */
function sources(dir) {
  const out = [];
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    if (entry.name.startsWith(".") || skip.has(entry.name)) continue;
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) out.push(...sources(full));
    else if (suffixes.some((s) => entry.name.endsWith(s))) out.push(full);
  }
  return out;
}

const files = sources(root);
// The tree, exactly. The checker resolves happily into `node_modules`, which
// is INSIDE the root and is not part of the tree muundo analyses: asking for a
// path prefix marked 775 of ky's calls as in-tree targets muundo was then
// blamed for calling `outside` — which is what they are.
const owned = new Set(files.map((f) => path.resolve(f)));
const program = ts.createProgram(files, {
  allowJs: true,
  checkJs: false,
  noEmit: true,
  target: ts.ScriptTarget.ESNext,
  module: ts.ModuleKind.ESNext,
  moduleResolution: ts.ModuleResolutionKind.Bundler,
  skipLibCheck: true,
});
const checker = program.getTypeChecker();

/** Where the thing this expression names is declared, following aliases. */
function symbolDeclaration(expression) {
  let symbol = checker.getSymbolAtLocation(expression);
  if (!symbol) return null;
  if (symbol.flags & ts.SymbolFlags.Alias) {
    try {
      symbol = checker.getAliasedSymbol(symbol);
    } catch {
      return null;
    }
  }
  const declaration = symbol.valueDeclaration || (symbol.declarations || [])[0];
  if (!declaration) return null;
  const where = declaration.getSourceFile();
  return {
    file: where.fileName,
    line: lineOf(where, declaration),
    owned: owned.has(path.resolve(where.fileName)),
  };
}

/** An overload SIGNATURE resolves to the implementation that carries it.
 *
 * `export function f(a: A): R;` above `export function f(x, y) { … }` is one
 * function written twice. The checker names the signature, muundo names the
 * implementation, and comparing the two positions called the same function a
 * wrong target on every overloaded name in the tree.
 */
function implementationOf(declaration) {
  if (declaration.body) return declaration;
  const symbol = declaration.symbol;
  const all = (symbol && symbol.declarations) || [];
  return all.find((d) => d.body) || declaration;
}

/** What the source calls this callee — muundo's spelling, so the two keys meet.
 *
 * A function literal invoked on the spot has no name, and muundo publishes
 * `<closure>` for it in every language. Taking the expression's TEXT instead
 * put a whole function body in the key, and those 15 calls matched nothing.
 */
function nameOf(named, source) {
  if (ts.isIdentifier(named) || ts.isPrivateIdentifier(named)) return named.text;
  let inner = named;
  while (ts.isParenthesizedExpression(inner)) inner = inner.expression;
  if (ts.isFunctionExpression(inner) || ts.isArrowFunction(inner)) return "<closure>";
  return named.getText(source);
}

/** The 1-based line a node starts on, in its own file. */
function lineOf(source, node) {
  return source.getLineAndCharacterOfPosition(node.getStart(source)).line + 1;
}

/** The declaration a call resolves to, or null.
 *
 * `new X()` names the TYPE, which is what muundo names and what the source
 * writes. Taking the resolved constructor instead points at the BASE class
 * whenever the constructor is inherited — 108 sites on excalidraw, where
 * `new LocalFileManager(…)` resolved to `FileManager`'s constructor.
 */
function declarationOf(node) {
  if (ts.isNewExpression(node)) {
    const type = symbolDeclaration(node.expression);
    if (type) return type;
  }
  const signature = checker.getResolvedSignature(node);
  const resolved = signature && signature.declaration;
  if (!resolved) return null;
  const declaration = implementationOf(resolved);
  // A SIGNATURE WITH NO BODY IS A TYPE, not the code that runs. The checker
  // resolves `createUndoAction(history)` to the call signature of the type
  // alias it is annotated with, and `this.focusContainer()` to the interface
  // member that declares the property — while the value sits a few lines
  // away in the same tree. A code graph wants the value; 104 sites on
  // excalidraw named the type.
  if (!declaration.body) {
    const value = symbolDeclaration(node.expression);
    if (value && value.owned) return value;
  }
  const where = declaration.getSourceFile();
  return {
    file: where.fileName,
    line: lineOf(where, declaration),
    owned: owned.has(path.resolve(where.fileName)),
  };
}

for (const source of program.getSourceFiles()) {
  // OWNED, not merely under the root. `node_modules` sits inside it, and the
  // program pulls those files in as soon as they exist: with ky's
  // dependencies installed the checker reported 653 call sites from files
  // muundo never reads, every one of them counted as a call it had missed.
  if (source.isDeclarationFile || !owned.has(path.resolve(source.fileName))) continue;
  if (cleanOnly && program.getSyntacticDiagnostics(source).length > 0) continue;
  const relative = path.relative(root, source.fileName);
  const visit = (node) => {
    if (ts.isCallExpression(node) || ts.isNewExpression(node)) {
      // The line the NAME is on, which is where muundo files the call too.
      const named = ts.isPropertyAccessExpression(node.expression)
        ? node.expression.name
        : node.expression;
      const target = declarationOf(node);
      process.stdout.write(
        JSON.stringify({
          file: relative,
          line: lineOf(source, named),
          // The NAME the source writes at the call. JavaScript puts several
          // calls on one line more than any other language — `await ky(u).text()`
          // is two — and a line alone cannot say which answer belongs to which.
          name: nameOf(named, source),
          target: target ? target.file : null,
          targetLine: target ? target.line : null,
          targetOwned: target ? target.owned : false,
        }) + "\n",
      );
    }
    ts.forEachChild(node, visit);
  };
  visit(source);
}
