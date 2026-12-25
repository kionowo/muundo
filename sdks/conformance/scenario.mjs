// The conformance scenario, through the TypeScript SDK (its built `dist/`).
import { MuundoClient, MuundoError } from "../typescript/dist/index.js";

const url = process.env.MUUNDO_URL;
const declaration = process.env.MUUNDO_DECLARATION;
const client = new MuundoClient(url, { apiKey: "secret" });

function expect(condition, what) {
  if (!condition) {
    console.error(`typescript: ${what}`);
    process.exit(1);
  }
}

async function refused(call, status, reason) {
  try {
    await call();
  } catch (error) {
    expect(error instanceof MuundoError && error.status === status && error.reason === reason,
      `refusal ${error.status} ${error.reason}`);
    return;
  }
  expect(false, `no refusal where ${reason} was expected`);
}

expect((await client.health()).status === "ok", "health");
expect((await client.info()).name === "muundo-server", "info");
const report = await client.analyze("tree");
expect(report.entities.length === 2, "analyze");
expect((await client.verify("tree", report)).verified === true, "verify");
const saved = await client.snapshot("tree", { ref: "head" });
expect(saved.complete && saved.ref === "head", "snapshot");
const found = (await client.query("search", { words: "load", excerpts: true })).result[0];
expect(found.qualified_name === "db/store.py::load" && found.excerpt.text.startsWith("def load"), "search");
const callers = await client.query("callers", { name: "load" });
expect(callers.result[0].entity === "web/page.py::show", "query");
const impact = await client.query("impact", { name: "db/store.py" });
expect(impact.result.files_to_recheck.join(",") === "db/store.py,web/page.py", "impact");
const verdict = await client.architecture(declaration, "toml", { draw: "mermaid" });
expect(verdict.verdict === "violated" && verdict.diagram.includes("muundo_observed"), "architecture");
await refused(() => client.architecture("version = 2", "toml"), 400, "invalid_declaration");
await refused(() => new MuundoClient(url, { apiKey: "wrong" }).analyze("tree"), 401, "invalid_api_key");
console.log("typescript: ok");
