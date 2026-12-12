import { GithubVfsError } from "./errors.js";
import type { ResolvedOptions } from "./options.js";
import { gitBlobSha, sleep } from "./util.js";

export type RequestKind = "resolve" | "tree" | "blob" | "raw" | "graphql";

export interface HttpRequest {
  kind: RequestKind;
  url: string;
  method?: "GET" | "POST";
  headers?: Record<string, string>;
  body?: string;
  signal?: AbortSignal | undefined;
}

export interface HttpResult {
  status: number;
  type: ResponseType;
  headers: Headers;
  bytes: Uint8Array;
}

const RETRYABLE = new Set([429, 500, 502, 503, 504]);
const decoder = new TextDecoder();

function isRateLimit(headers: Headers, body: string): boolean {
  return headers.get("x-ratelimit-remaining") === "0" || headers.has("retry-after") || /rate limit/i.test(body);
}

/** Milliseconds the server asked for, or undefined when it named no wait. */
function requestedDelay(headers: Headers): number | undefined {
  const retryAfter = headers.get("retry-after");
  if (retryAfter !== null) {
    const seconds = Number(retryAfter);
    if (Number.isFinite(seconds)) return Math.max(0, seconds * 1000);
    const date = Date.parse(retryAfter);
    if (Number.isFinite(date)) return Math.max(0, date - Date.now());
  }
  if (headers.get("x-ratelimit-remaining") === "0") {
    const reset = headers.get("x-ratelimit-reset");
    if (reset && /^\d+$/.test(reset)) return Math.max(0, Number(reset) * 1000 - Date.now());
  }
  return undefined;
}

function snippet(body: string): string {
  const text = body.trim().replace(/\s+/g, " ");
  return text.length > 200 ? `${text.slice(0, 200)}…` : text;
}

/** Sends GitHub requests with authentication, API versioning, and the spec's retry policy. */
export class HttpClient {
  readonly #options: ResolvedOptions;
  readonly #report: (error: GithubVfsError) => void;

  constructor(options: ResolvedOptions, report: (error: GithubVfsError) => void) {
    this.#options = options;
    this.#report = report;
  }

  get hasToken(): boolean {
    return this.#options.token !== undefined;
  }

  async #token(): Promise<string | undefined> {
    const source = this.#options.token;
    if (source === undefined) return undefined;
    const token = typeof source === "function" ? await source() : source;
    if (typeof token !== "string" || token === "") throw new GithubVfsError("EACCES", "token function returned no token");
    return token;
  }

  /** Validate the HTTP span before installing a window. A 200 is always a whole blob. */
  async content(request: HttpRequest, file: { sha: string; len: number }, range?: [number, number]): Promise<Uint8Array> {
    const { status, headers, bytes, type } = await this.send(request);
    const invalid = (reason: string): never => {
      const error = new GithubVfsError("EIO", `blob ${file.sha}: ${reason}`, { status });
      this.#report(error);
      throw error;
    };
    if (status === 206 && range) {
      const [start, end] = range;
      const header = headers.get("content-range");
      const match = header?.match(/^bytes (\d+)-(\d+)\/(\d+|\*)$/i);
      // Browser CORS filtering can hide a valid Content-Range.
      const hidden = header === null && type === "cors";
      const matches = match && Number(match[1]) === start && Number(match[2]) === end - 1
        && (match[3] === "*" || Number(match[3]) === file.len);
      if (bytes.length !== end - start || (!hidden && !matches)) {
        invalid("inconsistent partial response");
      }
      if (start !== 0 || end !== file.len) return bytes;
    } else if (status !== 200) {
      invalid(`unexpected HTTP ${status}`);
    }
    if (bytes.length !== file.len || (await gitBlobSha(bytes)) !== file.sha) invalid("failed integrity check");
    return range && bytes.length !== range[1] - range[0] ? bytes.slice(...range) : bytes;
  }

  async send(request: HttpRequest): Promise<HttpResult> {
    try {
      return await this.#send(request);
    } catch (error) {
      const failure = error instanceof GithubVfsError
        ? error
        : new GithubVfsError("EIO", `${request.kind} ${request.url}: ${error instanceof Error ? error.message : String(error)}`, { cause: error });
      this.#report(failure);
      throw failure;
    }
  }

  async #send(request: HttpRequest): Promise<HttpResult> {
    const options = this.#options;
    const method = request.method ?? "GET";
    const headers: Record<string, string> = { ...request.headers };
    if (options.userAgent !== undefined) headers["User-Agent"] = options.userAgent;
    if (request.kind !== "raw") {
      const token = await this.#token();
      if (token !== undefined) headers.Authorization = `Bearer ${token}`;
    }
    if (request.kind === "resolve" || request.kind === "tree" || request.kind === "blob") {
      headers["X-GitHub-Api-Version"] = options.apiVersion;
    }
    const label = `${request.kind} ${method} ${request.url}`;

    for (let attempt = 0; ; attempt++) {
      let response: Response;
      let bytes: Uint8Array;
      try {
        const init: RequestInit = { method, headers };
        if (request.body !== undefined) init.body = request.body;
        if (request.signal !== undefined) init.signal = request.signal;
        request.signal?.throwIfAborted();
        response = await options.fetch(request.url, init);
        bytes = new Uint8Array(await response.arrayBuffer());
        request.signal?.throwIfAborted();
      } catch (error) {
        if (request.signal?.aborted) throw new GithubVfsError("EIO", `${label}: aborted`, { cause: error });
        if (attempt >= options.maxRetries) {
          throw new GithubVfsError("EIO", `${label}: ${error instanceof Error ? error.message : String(error)}`, { cause: error });
        }
        await this.#wait(options.retryBaseDelayMs * 2 ** attempt, label, undefined, request.signal);
        continue;
      }

      if (response.status >= 200 && response.status < 300) {
        return { status: response.status, type: response.type, headers: response.headers, bytes };
      }

      const body = decoder.decode(bytes);
      const rateLimited = response.status === 403 && isRateLimit(response.headers, body);
      const detail = `${label} returned ${response.status}${body ? `: ${snippet(body)}` : ""}`;
      if (!RETRYABLE.has(response.status) && !rateLimited) {
        const code = response.status === 401 || response.status === 403 ? "EACCES" : "EIO";
        throw new GithubVfsError(code, detail, { status: response.status });
      }
      if (attempt >= options.maxRetries) {
        throw new GithubVfsError("EIO", `${detail} (after ${attempt + 1} attempts)`, { status: response.status });
      }
      const delay = requestedDelay(response.headers) ?? options.retryBaseDelayMs * 2 ** attempt;
      await this.#wait(delay, detail, response.status, request.signal);
    }
  }

  async #wait(delay: number, detail: string, status: number | undefined, signal: AbortSignal | undefined): Promise<void> {
    if (delay > this.#options.maxRetryDelayMs) {
      throw new GithubVfsError("EIO", `${detail}; retry would wait ${Math.ceil(delay / 1000)}s`, status === undefined ? {} : { status });
    }
    try {
      await sleep(delay, signal);
    } catch (error) {
      throw new GithubVfsError("EIO", `${detail}; aborted while waiting to retry`, { cause: error });
    }
  }
}
