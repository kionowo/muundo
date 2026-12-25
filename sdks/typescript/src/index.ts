/**
 * Muundo HTTP client for TypeScript / JavaScript.
 *
 * A thin client over the muundo analysis server, built on the global `fetch`
 * (Node 18+ and every modern browser), with no dependencies. It wraps the seven
 * endpoints — `health`, `info`, `analyze`, `verify`, `snapshot`, `query` and
 * `architecture` — sends the `X-API-Key` header, and throws a typed
 * {@link MuundoError} carrying the server's stable `reason` code. Every answer
 * is returned as parsed JSON; a report's shape is versioned by its `version`
 * field.
 *
 * ```ts
 * import { MuundoClient } from "@muundo/client";
 * const client = new MuundoClient("http://localhost:8080", { apiKey: "..." });
 * const report = await client.analyze("/path/to/repo", { languages: ["python"] });
 * console.log(report.repository_name, report.entities.length);
 * ```
 */

/** The liveness probe response. */
export interface Health {
  status: string;
  version: string;
}

/** The server's identity and the languages it can parse. */
export interface Info {
  name: string;
  version: string;
  description: string;
  supported_languages: string[];
}

/** The analysis report. Large and versioned by `version`; typed loosely here. */
export interface AnalysisReport {
  repository_name: string;
  version: string;
  entities: unknown[];
  [key: string]: unknown;
}

/** Options for {@link MuundoClient.analyze}. */
export interface AnalyzeOptions {
  languages?: string[];
  includeCallGraph?: boolean;
  includeDocCoverage?: boolean;
}

/** The verdict of {@link MuundoClient.verify}. `verified: false` is an answer. */
export interface VerifyVerdict {
  verified: boolean;
  [key: string]: unknown;
}

/** Options for {@link MuundoClient.snapshot}. */
export interface SnapshotOptions {
  /** A name to point at the snapshot, e.g. `base` or `head`. */
  ref?: string;
  label?: string;
  /** The source revision. Context, never identity. */
  revision?: string;
}

/** What {@link MuundoClient.snapshot} stored. */
export interface SnapshotSaved {
  id: string;
  reused: boolean;
  ref: string | null;
  /** Whether the analysis read the whole tree. */
  complete: boolean;
}

/** The questions a stored snapshot answers. */
export type QueryKind =
  | "search" | "entity" | "callers" | "callees" | "impact" | "file" | "files" | "summary" | "freshness";

/** Options for {@link MuundoClient.query}. */
export interface QueryOptions {
  /** For `search`: the words a name would hold, e.g. `load go mod`. */
  words?: string;
  /** The declaration, for `entity`, `callers`, `callees` and `impact` — `Class.method` is enough; `impact` also takes a file. */
  name?: string;
  /** The file, for `file`; for `files`, only the paths that start with it. */
  path?: string;
  /** The tree to check against, for `freshness`. */
  root?: string;
  /** Which snapshot; the server's default is `head`. */
  snapshot?: string;
  depth?: number;
  maxItems?: number;
  /** The largest answer wanted, in bytes of its JSON; the bound kept is named in `fitted_to_bytes`. */
  maxBytes?: number;
  /** Pass over this many items of each list: a cut list's `next_offset`, for its next page. */
  offset?: number;
  top?: number;
  /** Give each place the code there, from a file that still hashes the same. */
  excerpts?: boolean;
}

/** A declaration's language. */
export type DeclarationFormat =
  | "toml" | "json" | "yaml" | "structurizr" | "plantuml" | "mermaid" | "markdown";

/** Options for {@link MuundoClient.architecture}. */
export interface ArchitectureOptions {
  /** Which snapshot; the server's default is `head`. */
  snapshot?: string;
  /** Evidence listed per rule, 1 to 1000 (default 20). */
  maxItems?: number;
  /** Also answer `diagram`, drawn in this language. */
  draw?: "mermaid" | "plantuml" | "structurizr" | "markdown";
}

/** The verdict of {@link MuundoClient.architecture}. A violated rule is an answer. */
export interface ArchitectureVerdict {
  verdict: "held" | "not_excluded" | "violated";
  rules: unknown[];
  requirements?: unknown[];
  crossings: unknown[];
  diagram?: string;
  [key: string]: unknown;
}

/** Options for constructing a {@link MuundoClient}. */
export interface ClientOptions {
  apiKey?: string;
  /** Request timeout in milliseconds (default 60000). */
  timeoutMs?: number;
}

/** A refused or failed request. `reason` is the server's stable code, or null. */
export class MuundoError extends Error {
  readonly status: number;
  readonly reason: string | null;

  constructor(status: number, reason: string | null, message: string) {
    super(`${status} ${reason ?? "error"}: ${message}`);
    this.name = "MuundoError";
    this.status = status;
    this.reason = reason;
  }
}

/** A client for one muundo server. */
export class MuundoClient {
  private readonly baseUrl: string;
  private readonly apiKey?: string;
  private readonly timeoutMs: number;

  constructor(baseUrl: string, options: ClientOptions = {}) {
    // Trailing slashes are cut one at a time: `/\/+$/` backtracks
    // quadratically on a long run of slashes not at the end.
    let end = baseUrl.length;
    while (end > 0 && baseUrl[end - 1] === "/") end--;
    this.baseUrl = baseUrl.slice(0, end);
    this.apiKey = options.apiKey;
    this.timeoutMs = options.timeoutMs ?? 60000;
  }

  /** The liveness probe. */
  health(): Promise<Health> {
    return this.request<Health>("GET", "/health", undefined, false);
  }

  /** The server's identity and capability. */
  info(): Promise<Info> {
    return this.request<Info>("GET", "/info", undefined, false);
  }

  /** Analyse `root` and return the report. Throws {@link MuundoError} on failure. */
  analyze(root: string, options: AnalyzeOptions = {}): Promise<AnalysisReport> {
    const body = {
      root,
      languages: options.languages ?? [],
      include_call_graph: options.includeCallGraph ?? true,
      include_doc_coverage: options.includeDocCoverage ?? true,
    };
    return this.request<AnalysisReport>("POST", "/analyze", body, true);
  }

  /**
   * Check `report` against the tree at `root`. A tree that no longer matches
   * is `verified: false`; a {@link MuundoError} means nothing was checked.
   */
  verify(root: string, report: AnalysisReport): Promise<VerifyVerdict> {
    return this.request<VerifyVerdict>("POST", "/verify", { root, report }, true);
  }

  /** Analyse `root` and keep it in the server's store. */
  snapshot(root: string, options: SnapshotOptions = {}): Promise<SnapshotSaved> {
    const body = { root, ref: options.ref, label: options.label, revision: options.revision };
    return this.request<SnapshotSaved>("POST", "/snapshot", body, true);
  }

  /** Ask a stored snapshot one question, without analysing again. */
  query(kind: QueryKind, options: QueryOptions = {}): Promise<Record<string, unknown>> {
    const body = {
      kind,
      name: options.name,
      path: options.path,
      root: options.root,
      snapshot: options.snapshot,
      depth: options.depth,
      max_items: options.maxItems,
      max_bytes: options.maxBytes,
      offset: options.offset,
      top: options.top,
      words: options.words,
      excerpts: options.excerpts || undefined,
    };
    return this.request<Record<string, unknown>>("POST", "/query", body, true);
  }

  /** Check a stored snapshot against a declared architecture, given as text. */
  architecture(
    declaration: string,
    format: DeclarationFormat,
    options: ArchitectureOptions = {},
  ): Promise<ArchitectureVerdict> {
    const body = {
      declaration,
      format,
      snapshot: options.snapshot,
      max_items: options.maxItems,
      draw: options.draw,
    };
    return this.request<ArchitectureVerdict>("POST", "/architecture", body, true);
  }

  private async request<T>(
    method: string,
    path: string,
    body: unknown,
    authenticated: boolean,
  ): Promise<T> {
    const headers: Record<string, string> = {};
    if (body !== undefined) headers["Content-Type"] = "application/json";
    if (authenticated && this.apiKey !== undefined) headers["X-API-Key"] = this.apiKey;

    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), this.timeoutMs);
    let response: Response;
    try {
      response = await fetch(this.baseUrl + path, {
        method,
        headers,
        body: body === undefined ? undefined : JSON.stringify(body),
        signal: controller.signal,
      });
    } finally {
      clearTimeout(timer);
    }

    const text = await response.text();
    if (!response.ok) {
      throw errorFromBody(response.status, text);
    }
    return JSON.parse(text) as T;
  }
}

/** Build a {@link MuundoError} from a failed response body. */
function errorFromBody(status: number, text: string): MuundoError {
  let reason: string | null = null;
  let message = text || "request failed";
  try {
    const envelope = JSON.parse(text) as { error?: string; reason?: string };
    if (typeof envelope.error === "string") message = envelope.error;
    if (typeof envelope.reason === "string") reason = envelope.reason;
  } catch {
    // Not JSON — keep the raw text as the message.
  }
  return new MuundoError(status, reason, message);
}
