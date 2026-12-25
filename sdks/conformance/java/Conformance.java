// The conformance scenario, through the Java SDK.
import com.fasterxml.jackson.databind.JsonNode;
import dev.muundo.MuundoClient;
import dev.muundo.MuundoException;
import java.util.List;

public final class Conformance {
    private Conformance() {
    }

    /** One step that must be refused with this status and code. */
    private interface Call {
        void run() throws MuundoException;
    }

    private static void expect(boolean condition, String what) {
        if (!condition) {
            System.err.println("java: " + what);
            System.exit(1);
        }
    }

    private static void refused(Call call, int status, String reason) {
        try {
            call.run();
        } catch (MuundoException e) {
            expect(e.status() == status && reason.equals(e.reason()), "refusal " + e.status() + " " + e.reason());
            return;
        }
        expect(false, "no refusal where " + reason + " was expected");
    }

    public static void main(String[] args) throws MuundoException {
        String url = System.getenv("MUUNDO_URL");
        String declaration = System.getenv("MUUNDO_DECLARATION");
        MuundoClient c = new MuundoClient(url, "secret");
        expect(c.health().get("status").asText().equals("ok"), "health");
        expect(c.info().get("name").asText().equals("muundo-server"), "info");
        JsonNode report = c.analyze("tree", List.of(), true, true);
        expect(report.get("entities").size() == 2, "analyze");
        expect(c.verify("tree", report).get("verified").asBoolean(), "verify");
        JsonNode saved = c.snapshot("tree", "head", null, null);
        expect(saved.get("complete").asBoolean() && saved.get("ref").asText().equals("head"), "snapshot");
        JsonNode found = c.query("search", new MuundoClient.QueryOptions().words("load").excerpts(true))
                .get("result").get(0);
        expect(found.get("qualified_name").asText().equals("db/store.py::load")
                && found.get("excerpt").get("text").asText().startsWith("def load"), "search");
        JsonNode callers = c.query("callers", new MuundoClient.QueryOptions().name("load"));
        expect(callers.get("result").get(0).get("entity").asText().equals("web/page.py::show"), "query");
        JsonNode impact = c.query("impact", new MuundoClient.QueryOptions().name("db/store.py"));
        expect(impact.get("result").get("files_to_recheck").toString().equals("[\"db/store.py\",\"web/page.py\"]"), "impact");
        JsonNode verdict = c.architecture(declaration, "toml", new MuundoClient.ArchitectureOptions().draw("mermaid"));
        expect(verdict.get("verdict").asText().equals("violated")
                && verdict.get("diagram").asText().contains("muundo_observed"), "architecture");
        refused(() -> c.architecture("version = 2", "toml", null), 400, "invalid_declaration");
        refused(() -> new MuundoClient(url, "wrong").analyze("tree", List.of(), true, true), 401, "invalid_api_key");
        System.out.println("java: ok");
    }
}
