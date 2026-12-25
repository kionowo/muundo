package dev.muundo;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;

import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.time.Duration;
import java.util.List;

/**
 * Muundo HTTP client for Java.
 *
 * <p>A thin client over the muundo analysis server, built on the JDK's
 * {@link java.net.http.HttpClient} (Java 11+) and Jackson for JSON. It wraps the
 * seven endpoints — {@link #health()}, {@link #info()},
 * {@link #analyze(String, List, boolean, boolean)},
 * {@link #verify(String, JsonNode)}, {@link #snapshot(String, String, String, String)},
 * {@link #query(String, QueryOptions)} and
 * {@link #architecture(String, String, ArchitectureOptions)} — sends the
 * {@code X-API-Key} header, and throws a {@link MuundoException} carrying the
 * server's stable {@code reason} code on any non-2xx response. Every answer comes
 * back as a Jackson {@link JsonNode}; a report's shape is versioned by its
 * {@code version} field.
 *
 * <pre>{@code
 * MuundoClient client = new MuundoClient("http://localhost:8080", "secret");
 * JsonNode report = client.analyze("/path/to/repo", List.of("java", "python"), true, true);
 * System.out.println(report.get("repository_name").asText());
 * }</pre>
 */
public final class MuundoClient {

    private final String baseUrl;
    private final String apiKey;
    private final HttpClient http;
    private final ObjectMapper mapper = new ObjectMapper();

    /** A client for {@code baseUrl} with no API key (health and info only). */
    public MuundoClient(String baseUrl) {
        this(baseUrl, null);
    }

    /** A client for {@code baseUrl} that sends {@code apiKey} with every authenticated request. */
    public MuundoClient(String baseUrl, String apiKey) {
        this.baseUrl = baseUrl.replaceAll("/+$", "");
        this.apiKey = apiKey;
        this.http = HttpClient.newBuilder().connectTimeout(Duration.ofSeconds(60)).build();
    }

    /** The liveness probe. */
    public JsonNode health() throws MuundoException {
        return send(HttpRequest.newBuilder(URI.create(baseUrl + "/health")).GET());
    }

    /** The server's identity and the languages it can parse. */
    public JsonNode info() throws MuundoException {
        return send(HttpRequest.newBuilder(URI.create(baseUrl + "/info")).GET());
    }

    /**
     * Analyse {@code root} and return the report. An empty {@code languages}
     * means every supported language.
     */
    public JsonNode analyze(
            String root, List<String> languages, boolean includeCallGraph, boolean includeDocCoverage)
            throws MuundoException {
        ObjectNode body = mapper.createObjectNode();
        body.put("root", root);
        body.set("languages", mapper.valueToTree(languages == null ? List.of() : languages));
        body.put("include_call_graph", includeCallGraph);
        body.put("include_doc_coverage", includeDocCoverage);
        return post("/analyze", body);
    }

    /**
     * Check {@code report} against the tree at {@code root}. A tree that no
     * longer matches is {@code "verified": false} — an answer; an exception means
     * nothing was checked.
     */
    public JsonNode verify(String root, JsonNode report) throws MuundoException {
        ObjectNode body = mapper.createObjectNode();
        body.put("root", root);
        body.set("report", report);
        return post("/verify", body);
    }

    /**
     * Analyse {@code root} and keep it in the server's store. {@code ref} names
     * it ({@code base}, {@code head}); {@code revision} is context, never
     * identity. Any of the three may be {@code null}.
     */
    public JsonNode snapshot(String root, String ref, String label, String revision)
            throws MuundoException {
        ObjectNode body = mapper.createObjectNode();
        body.put("root", root);
        putPresent(body, "ref", ref);
        putPresent(body, "label", label);
        putPresent(body, "revision", revision);
        return post("/snapshot", body);
    }

    /**
     * Ask a stored snapshot one question, without analysing again. {@code kind}
     * is {@code search} (with words), {@code entity}, {@code callers} or
     * {@code callees} or {@code impact} (with a name — {@code Class.method} is enough),
     * {@code file} (with a path), {@code summary}, or {@code freshness} (with a
     * root).
     */
    public JsonNode query(String kind, QueryOptions options) throws MuundoException {
        ObjectNode body = mapper.createObjectNode();
        body.put("kind", kind);
        QueryOptions o = options == null ? new QueryOptions() : options;
        putPresent(body, "name", o.name);
        putPresent(body, "path", o.path);
        putPresent(body, "root", o.root);
        putPresent(body, "snapshot", o.snapshot);
        putPresent(body, "depth", o.depth);
        putPresent(body, "max_items", o.maxItems);
        putPresent(body, "max_bytes", o.maxBytes);
        putPresent(body, "offset", o.offset);
        putPresent(body, "top", o.top);
        putPresent(body, "words", o.words);
        if (o.excerpts) {
            body.put("excerpts", true);
        }
        return post("/query", body);
    }

    /**
     * Check a stored snapshot against a declared architecture, given as text in
     * {@code format} ({@code toml}, {@code json}, {@code yaml},
     * {@code structurizr}, {@code plantuml}, {@code mermaid}, {@code markdown}).
     * A violated rule is {@code "verdict": "violated"} — an answer, not an
     * exception.
     */
    public JsonNode architecture(String declaration, String format, ArchitectureOptions options)
            throws MuundoException {
        ObjectNode body = mapper.createObjectNode();
        body.put("declaration", declaration);
        body.put("format", format);
        ArchitectureOptions o = options == null ? new ArchitectureOptions() : options;
        putPresent(body, "snapshot", o.snapshot);
        putPresent(body, "max_items", o.maxItems);
        putPresent(body, "draw", o.draw);
        return post("/architecture", body);
    }

    /** The optional parts of a {@link #query(String, QueryOptions)}; each setter returns this. */
    public static final class QueryOptions {
        private String name;
        private String path;
        private String root;
        private String snapshot;
        private Integer depth;
        private Integer maxItems;
        private Long maxBytes;
        private Integer offset;
        private Integer top;
        private String words;
        private boolean excerpts;

        /** For {@code search}: the words a name would hold, e.g. {@code load go mod}. */
        public QueryOptions words(String value) {
            this.words = value;
            return this;
        }

        /** Give each place the code there, from a file that still hashes the same. */
        public QueryOptions excerpts(boolean value) {
            this.excerpts = value;
            return this;
        }

        /** The declaration, for {@code entity}, {@code callers}, {@code callees} and {@code impact}. */
        public QueryOptions name(String value) {
            this.name = value;
            return this;
        }

        /** The file, for {@code file}; for {@code files}, only the paths that start with it. */
        public QueryOptions path(String value) {
            this.path = value;
            return this;
        }

        /** The tree to check against, for {@code freshness}. */
        public QueryOptions root(String value) {
            this.root = value;
            return this;
        }

        /** Which snapshot; the server's default is {@code head}. */
        public QueryOptions snapshot(String value) {
            this.snapshot = value;
            return this;
        }

        /** How many hops to walk, for {@code callers}, {@code callees} and {@code impact}. */
        public QueryOptions depth(int value) {
            this.depth = value;
            return this;
        }

        /** Keep at most this many items; every cut is declared. */
        public QueryOptions maxItems(int value) {
            this.maxItems = value;
            return this;
        }

        /** The largest answer wanted, in bytes of its JSON; the bound kept is named in {@code fitted_to_bytes}. */
        public QueryOptions maxBytes(long value) {
            this.maxBytes = value;
            return this;
        }

        /** Pass over this many items of each list: a cut list's {@code next_offset}, for its next page. */
        public QueryOptions offset(int value) {
            this.offset = value;
            return this;
        }

        /** How many hubs and hotspots to name, for {@code summary}. */
        public QueryOptions top(int value) {
            this.top = value;
            return this;
        }
    }

    /** The optional parts of an {@link #architecture(String, String, ArchitectureOptions)}. */
    public static final class ArchitectureOptions {
        private String snapshot;
        private Integer maxItems;
        private String draw;

        /** Which snapshot; the server's default is {@code head}. */
        public ArchitectureOptions snapshot(String value) {
            this.snapshot = value;
            return this;
        }

        /** Evidence listed per rule, 1 to 1000 (default 20). */
        public ArchitectureOptions maxItems(int value) {
            this.maxItems = value;
            return this;
        }

        /** Also answer {@code diagram}: {@code mermaid}, {@code plantuml}, {@code structurizr} or {@code markdown}. */
        public ArchitectureOptions draw(String value) {
            this.draw = value;
            return this;
        }
    }

    /** Put {@code value} under {@code key} when it was given: the server applies its own defaults. */
    private static void putPresent(ObjectNode body, String key, String value) {
        if (value != null) {
            body.put(key, value);
        }
    }

    /** The same, for a number. */
    private static void putPresent(ObjectNode body, String key, Integer value) {
        if (value != null) {
            body.put(key, value);
        }
    }

    /** The same, for a number that may not fit an int, such as a byte budget. */
    private static void putPresent(ObjectNode body, String key, Long value) {
        if (value != null) {
            body.put(key, value);
        }
    }

    /** An authenticated POST of a JSON body. */
    private JsonNode post(String path, ObjectNode body) throws MuundoException {
        String payload;
        try {
            payload = mapper.writeValueAsString(body);
        } catch (com.fasterxml.jackson.core.JsonProcessingException e) {
            throw new MuundoException(0, null, "could not encode the request: " + e.getMessage());
        }
        HttpRequest.Builder request = HttpRequest.newBuilder(URI.create(baseUrl + path))
                .header("Content-Type", "application/json")
                .POST(HttpRequest.BodyPublishers.ofString(payload));
        if (apiKey != null) {
            request.header("X-API-Key", apiKey);
        }
        return send(request);
    }

    private JsonNode send(HttpRequest.Builder request) throws MuundoException {
        HttpResponse<String> response;
        try {
            response = http.send(request.timeout(Duration.ofSeconds(60)).build(),
                    HttpResponse.BodyHandlers.ofString());
        } catch (java.io.IOException | InterruptedException e) {
            if (e instanceof InterruptedException) {
                Thread.currentThread().interrupt();
            }
            throw new MuundoException(0, null, "request failed: " + e.getMessage());
        }

        String text = response.body();
        if (response.statusCode() < 200 || response.statusCode() >= 300) {
            throw errorFromBody(response.statusCode(), text);
        }
        try {
            return mapper.readTree(text);
        } catch (com.fasterxml.jackson.core.JsonProcessingException e) {
            throw new MuundoException(response.statusCode(), null,
                    "could not decode the response: " + e.getMessage());
        }
    }

    private MuundoException errorFromBody(int status, String text) {
        String message = (text == null || text.isEmpty()) ? "request failed" : text;
        String reason = null;
        try {
            JsonNode envelope = mapper.readTree(text);
            if (envelope.hasNonNull("error")) {
                message = envelope.get("error").asText();
            }
            if (envelope.hasNonNull("reason")) {
                reason = envelope.get("reason").asText();
            }
        } catch (com.fasterxml.jackson.core.JsonProcessingException ignored) {
            // Not JSON — keep the raw text as the message.
        }
        return new MuundoException(status, reason, message);
    }
}
