import { beginLoad, loadingOf, type BlobCache, type PendingLoad } from "./cache.js";
import { GithubVfsError, fail, readError } from "./errors.js";
import { HttpClient, type HttpResult } from "./http.js";
import { resolveOptions, type GithubMountOptions, type ResolvedOptions } from "./options.js";
import { TreeIndex, validName, type FileNode, type TreeEntry } from "./tree.js";
import { Semaphore, compareUtf8, encodeSegments, forEachLimited, gitBlobSha, isPromiseLike, pathComponents, utf8 } from "./util.js";

export interface FileStat {
  fileType: "file" | "directory";
  len: number;
}

export interface DirEntry extends FileStat {
  name: string;
}

export interface OpenMode {
  read?: boolean;
  write?: boolean;
  create?: boolean;
  createNew?: boolean;
  truncate?: boolean;
  append?: boolean;
}

export interface PrefetchOptions {
  /** Directory or file to load. Default `/`. */
  path?: string;
  /** Largest file to load. Default `batchMaxFileBytes`, capped at `largeFileBytes`. */
  maxFileBytes?: number;
  signal?: AbortSignal;
}

export interface PrefetchReport {
  /** Files newly cached. */
  files: number;
  /** Bytes of those files. */
  bytes: number;
  /** Files that failed to load; `onError` received each failure. */
  failed: number;
}

/** The context argument `@tinysandbox/js-runtime` passes to every Vfs method. */
export interface RuntimeVfsContext {
  readonly signal?: AbortSignal;
}

/** `@tinysandbox/js-runtime`'s `Vfs` interface. */
export interface RuntimeVfs {
  stat(path: string, context?: RuntimeVfsContext): FileStat;
  readdir(path: string, context?: RuntimeVfsContext): Array<{ name: string; metadata: FileStat }>;
  mkdir(path: string, context?: RuntimeVfsContext): never;
  rename(from: string, to: string, context?: RuntimeVfsContext): never;
  unlink(path: string, context?: RuntimeVfsContext): never;
  rmdir(path: string, context?: RuntimeVfsContext): never;
  open(path: string, mode: OpenMode, context?: RuntimeVfsContext): number;
  readAt(handle: number, offset: number, buffer: Uint8Array, context?: RuntimeVfsContext): number | Promise<number>;
  writeAt(handle: number, offset: number, data: Uint8Array, context?: RuntimeVfsContext): never;
  truncate(handle: number, len: number, context?: RuntimeVfsContext): never;
  close(handle: number, context?: RuntimeVfsContext): void;
}

/** A request from `@tinysandbox/tinysandbox`'s custom mount. */
export interface SandboxVfsRequest {
  path?: string;
  from?: string;
  to?: string;
  mode?: OpenMode;
  handle?: number;
  offset?: number;
  len?: number;
  data?: Uint8Array;
}

// Resolve against the consumer's ambient types without importing Node in portable builds.
type SandboxBytes = typeof globalThis extends { Buffer: { prototype: infer B extends Uint8Array } } ? B : Uint8Array;

/** `@tinysandbox/tinysandbox`'s `JsVfs` interface for `{ type: 'custom' }` mounts. */
export interface SandboxVfs {
  stat(request: SandboxVfsRequest): FileStat;
  readdir(request: SandboxVfsRequest): DirEntry[];
  mkdir(request: SandboxVfsRequest): never;
  rename(request: SandboxVfsRequest): never;
  unlink(request: SandboxVfsRequest): never;
  rmdir(request: SandboxVfsRequest): never;
  open(request: SandboxVfsRequest): number;
  readAt(request: SandboxVfsRequest): SandboxBytes | Promise<SandboxBytes>;
  writeAt(request: SandboxVfsRequest): never;
  truncate(request: SandboxVfsRequest): never;
  close(request: SandboxVfsRequest): void;
}

interface RangeWindow {
  start: number;
  bytes: Uint8Array;
  /** Requested size before clipping to the file. */
  size: number;
}

interface Handle {
  file: FileNode;
  bytes?: Uint8Array;
  window?: RangeWindow;
}

interface TreeListing {
  truncated: boolean;
  tree: TreeEntry[];
}

const SHA = /^[0-9a-f]{40}$/;
const BLOB_FIELDS = "... on Blob { oid byteSize isBinary isTruncated text }";

function copyInto(bytes: Uint8Array, from: number, buffer: Uint8Array): number {
  const count = Math.min(buffer.length, bytes.length - from);
  if (count <= 0) return 0;
  buffer.set(bytes.subarray(from, from + count));
  return count;
}

/** True when a failure came from a cancelled request rather than from GitHub. */
function isAbort(error: unknown): boolean {
  if (!(error instanceof Error)) return false;
  if (error.name === "AbortError" || error.name === "TimeoutError") return true;
  return error instanceof GithubVfsError && (/: aborted/.test(error.message) || isAbort(error.cause));
}

function readOnly(): never {
  fail("EACCES", "read-only GitHub mount");
}

function badHandle(): never {
  fail("EBADF");
}

function nonNegative(value: unknown, name: string): number {
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0) fail("EINVAL", `${name} must be a non-negative safe integer`);
  return value;
}

/**
 * A read-only GitHub repository mounted at one commit. Metadata and cached
 * contents answer synchronously; only cache misses return promises.
 */
export class GithubMount {
  readonly owner: string;
  readonly repo: string;
  /** The commit every read is pinned to. */
  readonly commit: string;
  /** The mounted repository directory, or `""` for the root. */
  readonly subdir: string;
  readonly cache: BlobCache;

  readonly #options: ResolvedOptions;
  readonly #http: HttpClient;
  readonly #tree: TreeIndex;
  readonly #handles = new Map<number, Handle>();
  readonly #unbatchable = new Set<string>();
  readonly #report: (error: GithubVfsError) => void;
  #nextHandle = 1;

  private constructor(options: ResolvedOptions, http: HttpClient, report: (error: GithubVfsError) => void, commit: string, tree: TreeIndex) {
    this.#options = options;
    this.#http = http;
    this.#report = report;
    this.#tree = tree;
    this.owner = options.owner;
    this.repo = options.repo;
    this.commit = commit;
    this.subdir = options.subdir.join("/");
    this.cache = options.cache;
  }

  /** Resolves the ref, lists the tree, and returns the mount. */
  static async open(options: GithubMountOptions): Promise<GithubMount> {
    const resolved = resolveOptions(options);
    const report = (error: GithubVfsError) => {
      try {
        resolved.onError?.(error);
      } catch {
        // A diagnostics hook must not change filesystem behavior.
      }
    };
    const http = new HttpClient(resolved, report);
    const signal = options.signal;
    const commit = SHA.test(resolved.ref) ? resolved.ref : await resolveCommit(resolved, http, signal);
    const tree = new TreeIndex(resolved.subdir, report);
    await loadTree(resolved, http, tree, commit, signal);
    tree.finalize();
    return new GithubMount(resolved, http, report, commit, tree);
  }

  // ---- Metadata -----------------------------------------------------------

  stat(path: string): FileStat {
    const node = this.#tree.lookup(pathComponents(path));
    return node.kind === "dir" ? { fileType: "directory", len: 0 } : { fileType: "file", len: node.len };
  }

  readdir(path: string): DirEntry[] {
    const node = this.#tree.lookup(pathComponents(path));
    if (node.kind !== "dir") fail("ENOTDIR");
    return node.sorted.map(([name, child]) =>
      child.kind === "dir" ? { name, fileType: "directory", len: 0 } : { name, fileType: "file", len: child.len });
  }

  mkdir(_path: string): never {
    readOnly();
  }

  rmdir(_path: string): never {
    readOnly();
  }

  unlink(_path: string): never {
    readOnly();
  }

  rename(_from: string, _to: string): never {
    readOnly();
  }

  // ---- Handles ------------------------------------------------------------

  open(path: string, mode: OpenMode = { read: true }): number {
    mode ??= {};
    const read = mode.read === true;
    const write = mode.write === true;
    if ((!read && !write) || (mode.truncate && !write) || (mode.append && !write)) fail("EINVAL", "invalid open mode");
    let node;
    try {
      node = this.#tree.lookup(pathComponents(path));
    } catch (error) {
      if (error instanceof GithubVfsError && error.code === "ENOENT" && mode.create) readOnly();
      throw error;
    }
    if (mode.createNew) fail("EEXIST");
    if (node.kind === "dir") fail("EISDIR");
    if (write || mode.truncate || mode.append) readOnly();
    const handle = this.#nextHandle++;
    this.#handles.set(handle, { file: node });
    return handle;
  }

  /**
   * Reads into `buffer` from `offset`. Returns the count directly when the
   * bytes are in memory and a promise otherwise.
   */
  readAt(handle: number, offset: number, buffer: Uint8Array, signal?: AbortSignal): number | Promise<number> {
    const state = this.#handles.get(handle);
    if (state === undefined) badHandle();
    nonNegative(offset, "offset");
    const file = state.file;
    if (buffer.length === 0 || offset >= file.len) return 0;
    if (file.len > this.#options.largeFileBytes) return this.#readLarge(state, offset, buffer, signal);

    const bytes = state.bytes ?? this.cache.get(file.sha);
    if (bytes !== undefined) {
      state.bytes = bytes;
      return copyInto(bytes, offset, buffer);
    }
    return this.#loadSmall(file, signal).then(
      (loaded) => {
        state.bytes = loaded;
        return copyInto(loaded, offset, buffer);
      },
      (error) => {
        throw readError(error);
      },
    );
  }

  /** Every handle is read-only, so writes report `EBADF`. */
  writeAt(_handle: number, _offset: number, _data: Uint8Array): never {
    badHandle();
  }

  truncate(_handle: number, _len: number): never {
    badHandle();
  }

  close(handle: number): void {
    if (!this.#handles.delete(handle)) badHandle();
  }

  // ---- Prefetch -----------------------------------------------------------

  /**
   * Loads small files ahead of use so synchronous reads succeed. Individual
   * failures count in `failed` instead of rejecting; an aborted signal rejects.
   */
  async prefetch(options: PrefetchOptions = {}): Promise<PrefetchReport> {
    const node = this.#tree.lookup(pathComponents(options.path ?? "/"));
    const maxFileBytes = Math.min(
      options.maxFileBytes === undefined ? this.#options.batchMaxFileBytes : nonNegative(options.maxFileBytes, "maxFileBytes"),
      this.#options.largeFileBytes,
    );
    const signal = options.signal;
    const range = node.kind === "dir" ? this.#tree.files.slice(node.firstFile, node.endFile) : [node];
    const seen = new Set<string>();
    let candidates: FileNode[] = [];
    for (const file of range) {
      if (file.len === 0 || file.len > maxFileBytes || seen.has(file.sha)) continue;
      if (this.cache.has(file.sha) || loadingOf(this.cache, file.sha)) continue;
      seen.add(file.sha);
      candidates.push(file);
    }

    const report: PrefetchReport = { files: 0, bytes: 0, failed: 0 };
    const loaded = (file: FileNode) => {
      report.files++;
      report.bytes += file.len;
    };

    const store = this.#options.blobStore;
    if (store) {
      const missing: FileNode[] = [];
      await forEachLimited(candidates, this.#options.concurrency, async (file) => {
        const bytes = await this.#fromStore(file);
        if (bytes) {
          this.cache.set(file.sha, bytes);
          loaded(file);
        } else missing.push(file);
      });
      const pending = new Set(missing);
      candidates = candidates.filter((file) => pending.has(file));
    }

    const singles: FileNode[] = [];
    const batchable: FileNode[] = [];
    for (const file of candidates) (this.#batchable(file) ? batchable : singles).push(file);

    const batches: FileNode[][] = [];
    let current: FileNode[] = [];
    let currentBytes = 0;
    for (const file of batchable) {
      if (current.length > 0 && (current.length >= this.#options.graphqlBatchFiles || currentBytes + file.len > this.#options.graphqlBatchBytes)) {
        batches.push(current);
        current = [];
        currentBytes = 0;
      }
      current.push(file);
      currentBytes += file.len;
    }
    if (current.length > 0) batches.push(current);

    const fallback: FileNode[] = [];
    await forEachLimited(batches, Math.min(2, this.#options.concurrency), async (batch) => {
      const loads = batch.map((file) => beginLoad(this.cache, file.sha));
      let results = new Map<string, Uint8Array>();
      try {
        results = await this.#graphqlFetch(batch, signal);
      } finally {
        for (const [index, file] of batch.entries()) {
          const bytes = results.get(file.sha);
          if (bytes) {
            this.cache.set(file.sha, bytes);
            loaded(file);
          } else fallback.push(file);
          loads[index]!.resolve(bytes);
        }
      }
      for (const file of batch) {
        const bytes = results.get(file.sha);
        if (bytes) await this.#toStore(file.sha, bytes);
      }
    });

    fallback.sort((a, b) => a.order - b.order);
    await forEachLimited([...singles, ...fallback], this.#options.concurrency, async (file) => {
      try {
        await this.#loadWith(file, signal, () => this.#fetchSingle(file, signal));
        loaded(file);
      } catch (error) {
        if (signal?.aborted) throw error;
        report.failed++;
      }
    });
    return report;
  }

  // ---- Adapters -----------------------------------------------------------

  /** The `Vfs` object for `@tinysandbox/js-runtime`. */
  runtimeVfs(): RuntimeVfs {
    return {
      stat: (path) => this.stat(path),
      readdir: (path) => this.readdir(path).map(({ name, fileType, len }) => ({ name, metadata: { fileType, len } })),
      mkdir: () => readOnly(),
      rename: () => readOnly(),
      unlink: () => readOnly(),
      rmdir: () => readOnly(),
      open: (path, mode) => this.open(path, mode),
      readAt: (handle, offset, buffer, context) => this.readAt(handle, offset, buffer, context?.signal),
      writeAt: (handle) => this.writeAt(handle, 0, new Uint8Array()),
      truncate: (handle) => this.truncate(handle, 0),
      close: (handle) => this.close(handle),
    };
  }

  /** The `JsVfs` object for an `@tinysandbox/tinysandbox` `{ type: 'custom' }` mount. */
  sandboxVfs(): SandboxVfs {
    const toBuffer = (buffer: Uint8Array, count: number): SandboxBytes => {
      const NodeBuffer = (globalThis as { Buffer?: { from(data: ArrayBufferLike, offset: number, length: number): Uint8Array } }).Buffer;
      return NodeBuffer ? NodeBuffer.from(buffer.buffer, buffer.byteOffset, count) : buffer.subarray(0, count);
    };
    const path = (request: SandboxVfsRequest) => {
      if (typeof request?.path !== "string") fail("EINVAL", "request.path is required");
      return request.path;
    };
    return {
      stat: (request) => this.stat(path(request)),
      readdir: (request) => this.readdir(path(request)),
      mkdir: () => readOnly(),
      rename: () => readOnly(),
      unlink: () => readOnly(),
      rmdir: () => readOnly(),
      open: (request) => this.open(path(request), request.mode ?? {}),
      readAt: (request) => {
        const buffer = new Uint8Array(nonNegative(request.len, "len"));
        const count = this.readAt(nonNegative(request.handle, "handle"), nonNegative(request.offset, "offset"), buffer);
        return isPromiseLike(count) ? Promise.resolve(count).then((n) => toBuffer(buffer, n)) : toBuffer(buffer, count);
      },
      writeAt: (request) => this.writeAt(nonNegative(request.handle, "handle"), 0, new Uint8Array()),
      truncate: (request) => this.truncate(nonNegative(request.handle, "handle"), 0),
      close: (request) => this.close(nonNegative(request.handle, "handle")),
    };
  }

  // ---- Loading ------------------------------------------------------------

  get #useGraphql(): boolean {
    return this.#options.graphql && this.#http.hasToken;
  }

  #batchable(file: FileNode): boolean {
    return this.#useGraphql && file.len <= this.#options.batchMaxFileBytes && !this.#unbatchable.has(file.sha);
  }

  /** Loads a small file through the cache, sharing in-flight loads of the same blob. */
  #loadSmall(file: FileNode, signal: AbortSignal | undefined): Promise<Uint8Array> {
    return this.#loadWith(file, signal, () => this.#fetchSmall(file, signal));
  }

  async #loadWith(file: FileNode, signal: AbortSignal | undefined, fetchBlob: () => Promise<Uint8Array>): Promise<Uint8Array> {
    for (;;) {
      const cached = this.cache.get(file.sha);
      if (cached !== undefined) return cached;
      const pending = loadingOf(this.cache, file.sha);
      if (pending !== undefined) {
        try {
          const bytes = await pending;
          if (bytes !== undefined) return bytes;
        } catch (error) {
          // Another caller's cancellation does not cancel this read.
          if (!isAbort(error) || signal?.aborted) throw error;
        }
        continue;
      }
      const load = beginLoad(this.cache, file.sha);
      try {
        const bytes = await fetchBlob();
        this.cache.set(file.sha, bytes);
        load.resolve(bytes);
        return bytes;
      } catch (error) {
        load.reject(error);
        throw error;
      }
    }
  }

  /**
   * Fetches one small blob. Readahead blobs are claimed before the first
   * await, so a read of one of them in the same tick waits for this batch.
   */
  #fetchSmall(file: FileNode, signal: AbortSignal | undefined): Promise<Uint8Array> {
    const extras = this.#batchable(file) ? this.#readahead(file) : [];
    const loads = extras.map((extra) => beginLoad(this.cache, extra.sha));
    return this.#fetchSmallBatch(file, extras, loads, signal);
  }

  async #fetchSmallBatch(file: FileNode, extras: FileNode[], loads: PendingLoad[], signal: AbortSignal | undefined): Promise<Uint8Array> {
    let results = new Map<string, Uint8Array>();
    try {
      const stored = await this.#fromStore(file);
      if (stored) return stored;
      if (this.#batchable(file)) results = await this.#graphqlFetch([file, ...extras], signal);
    } finally {
      for (const [index, extra] of extras.entries()) {
        const bytes = results.get(extra.sha);
        if (bytes) this.cache.set(extra.sha, bytes);
        loads[index]!.resolve(bytes);
      }
    }
    for (const [sha, bytes] of results) await this.#toStore(sha, bytes);
    const bytes = results.get(file.sha);
    if (bytes) return bytes;
    return this.#fetchSingle(file, signal);
  }

  /** Later files in mount order that join a batch for `file`. */
  #readahead(file: FileNode): FileNode[] {
    const options = this.#options;
    const extras: FileNode[] = [];
    if (options.readaheadFiles === 0) return extras;
    const seen = new Set([file.sha]);
    let total = file.len;
    const files = this.#tree.files;
    for (let index = file.order + 1; index < files.length && extras.length < options.readaheadFiles; index++) {
      const next = files[index]!;
      if (seen.has(next.sha) || next.len === 0 || next.len > options.largeFileBytes || !this.#batchable(next)) continue;
      if (this.cache.has(next.sha) || loadingOf(this.cache, next.sha)) continue;
      if (total + next.len > options.readaheadBytes) break;
      seen.add(next.sha);
      extras.push(next);
      total += next.len;
    }
    return extras;
  }

  /** Sends one GraphQL batch and returns the verified bodies. Never rejects. */
  async #graphqlFetch(files: FileNode[], signal: AbortSignal | undefined): Promise<Map<string, Uint8Array>> {
    const results = new Map<string, Uint8Array>();
    const aliases = files.map((file, index) => `b${index}: object(oid: "${file.sha}") { ${BLOB_FIELDS} }`).join(" ");
    const query = `query($owner: String!, $name: String!) { repository(owner: $owner, name: $name) { ${aliases} } }`;
    let repository: Record<string, unknown> | null | undefined;
    try {
      const response = await this.#http.send({
        kind: "graphql",
        method: "POST",
        url: this.#options.graphqlUrl,
        headers: { "Content-Type": "application/json", Accept: "application/json" },
        body: JSON.stringify({ query, variables: { owner: this.owner, name: this.repo } }),
        signal,
      });
      const json = JSON.parse(new TextDecoder().decode(response.bytes)) as { data?: { repository?: Record<string, unknown> | null } };
      repository = json?.data?.repository;
    } catch (error) {
      if (!(error instanceof GithubVfsError)) this.#report(new GithubVfsError("EIO", `graphql: malformed response`, { cause: error }));
      return results;
    }
    if (!repository || typeof repository !== "object") {
      this.#report(new GithubVfsError("EIO", "graphql: response has no repository"));
      return results;
    }
    await Promise.all(files.map(async (file, index) => {
      const node = repository[`b${index}`] as { text?: unknown; isBinary?: unknown; isTruncated?: unknown } | null | undefined;
      if (!node || typeof node !== "object") return;
      if (node.isBinary === true || node.isTruncated === true) {
        this.#unbatchable.add(file.sha);
        return;
      }
      if (typeof node.text !== "string" || node.isBinary !== false || node.isTruncated !== false) return;
      const bytes = utf8(node.text);
      if (bytes.length === file.len && (await gitBlobSha(bytes)) === file.sha) results.set(file.sha, bytes);
      else {
        // GraphQL text that does not hash back to the blob cannot round-trip; read it through REST from now on.
        this.#unbatchable.add(file.sha);
        this.#report(new GithubVfsError("EIO", `graphql text for ${file.sha} does not match the blob`));
      }
    }));
    return results;
  }

  /** One REST or raw request for a whole blob, verified against its SHA. */
  async #fetchSingle(file: FileNode, signal: AbortSignal | undefined): Promise<Uint8Array> {
    const response = await this.#bodyRequest(file, undefined, signal);
    const bytes = response.bytes;
    if (bytes.length !== file.len || (await gitBlobSha(bytes)) !== file.sha) {
      const error = new GithubVfsError("EIO", `blob ${file.sha} (${file.repoPath.join("/")}) failed its integrity check`);
      this.#report(error);
      throw error;
    }
    await this.#toStore(file.sha, bytes);
    return bytes;
  }

  #bodyRequest(file: FileNode, range: [number, number] | undefined, signal: AbortSignal | undefined): Promise<HttpResult> {
    const options = this.#options;
    const headers: Record<string, string> = {};
    if (range) headers.Range = `bytes=${range[0]}-${range[1] - 1}`;
    const repo = `${encodeURIComponent(this.owner)}/${encodeURIComponent(this.repo)}`;
    if (this.#http.hasToken || options.rawBaseUrl === null) {
      headers.Accept = "application/vnd.github.raw";
      return this.#http.send({ kind: "blob", url: `${options.apiBaseUrl}/repos/${repo}/git/blobs/${file.sha}`, headers, signal });
    }
    return this.#http.send({ kind: "raw", url: `${options.rawBaseUrl}/${repo}/${this.commit}/${encodeSegments(file.repoPath)}`, headers, signal });
  }

  #readLarge(state: Handle, offset: number, buffer: Uint8Array, signal: AbortSignal | undefined): number | Promise<number> {
    const window = state.window;
    if (window && offset >= window.start && offset < window.start + window.bytes.length) {
      return copyInto(window.bytes, offset - window.start, buffer);
    }
    const chunk = this.#options.rangeChunkBytes;
    const size = window && offset === window.start + window.bytes.length ? Math.min(window.size * 2, 8 * chunk) : chunk;
    const end = Math.min(offset + size, state.file.len);
    return this.#bodyRequest(state.file, [offset, end], signal).then(
      (response) => {
        let bytes = response.bytes;
        if (response.status === 200 && bytes.length === state.file.len) bytes = bytes.slice(offset, end);
        if (bytes.length !== end - offset) {
          const error = new GithubVfsError("EIO", `range ${offset}-${end} of ${state.file.sha} returned ${bytes.length} bytes`);
          this.#report(error);
          throw error;
        }
        state.window = { start: offset, bytes, size };
        return copyInto(bytes, 0, buffer);
      },
      (error) => {
        throw readError(error);
      },
    );
  }

  async #fromStore(file: FileNode): Promise<Uint8Array | undefined> {
    const store = this.#options.blobStore;
    if (!store) return undefined;
    try {
      const bytes = await store.get(file.sha);
      if (!bytes) return undefined;
      if (bytes.length === file.len && (await gitBlobSha(bytes)) === file.sha) return bytes;
      this.#report(new GithubVfsError("EIO", `blob store entry for ${file.sha} failed its integrity check`));
    } catch (error) {
      this.#report(new GithubVfsError("EIO", `blob store get ${file.sha} failed`, { cause: error }));
    }
    return undefined;
  }

  async #toStore(sha: string, bytes: Uint8Array): Promise<void> {
    const store = this.#options.blobStore;
    if (!store) return;
    try {
      await store.put(sha, bytes);
    } catch (error) {
      this.#report(new GithubVfsError("EIO", `blob store put ${sha} failed`, { cause: error }));
    }
  }
}

// ---- Mounting ---------------------------------------------------------------

function repoUrl(options: ResolvedOptions): string {
  return `${options.apiBaseUrl}/repos/${encodeURIComponent(options.owner)}/${encodeURIComponent(options.repo)}`;
}

async function resolveCommit(options: ResolvedOptions, http: HttpClient, signal: AbortSignal | undefined): Promise<string> {
  let response;
  try {
    response = await http.send({
      kind: "resolve",
      url: `${repoUrl(options)}/commits/${encodeSegments(options.ref.split("/"))}`,
      headers: { Accept: "application/vnd.github.sha" },
      signal,
    });
  } catch (error) {
    if (error instanceof GithubVfsError && (error.status === 404 || error.status === 422)) {
      throw new GithubVfsError("ENOENT", error.message, { status: error.status, cause: error });
    }
    throw error;
  }
  const sha = new TextDecoder().decode(response.bytes).trim();
  if (!SHA.test(sha)) throw new GithubVfsError("EIO", `resolve ${options.ref}: malformed commit SHA ${JSON.stringify(sha.slice(0, 80))}`);
  return sha;
}

async function loadTree(options: ResolvedOptions, http: HttpClient, index: TreeIndex, commit: string, signal: AbortSignal | undefined): Promise<void> {
  const limit = new Semaphore(options.concurrency);
  const isSubdir = options.subdir.length > 0;
  const rootTreeish = isSubdir ? `${commit}:${encodeSegments(options.subdir)}` : commit;

  const list = async (treeish: string, recursive: boolean, isRoot: boolean): Promise<TreeListing> => {
    let response;
    try {
      response = await limit.run(() => http.send({
        kind: "tree",
        url: `${repoUrl(options)}/git/trees/${treeish}${recursive ? "?recursive=1" : ""}`,
        headers: { Accept: "application/vnd.github+json" },
        signal,
      }));
    } catch (error) {
      if (error instanceof GithubVfsError && isRoot && (error.status === 404 || error.status === 422)) {
        const code = error.status === 422 && isSubdir ? "ENOTDIR" : "ENOENT";
        throw new GithubVfsError(code, error.message, { status: error.status, cause: error });
      }
      throw error;
    }
    let json: unknown;
    try {
      json = JSON.parse(new TextDecoder().decode(response.bytes));
    } catch (error) {
      throw new GithubVfsError("EIO", `tree ${treeish}: malformed JSON`, { cause: error });
    }
    const listing = json as { truncated?: unknown; tree?: unknown };
    if (!listing || !Array.isArray(listing.tree)) throw new GithubVfsError("EIO", `tree ${treeish}: response has no tree`);
    for (const entry of listing.tree as TreeEntry[]) {
      if (!entry || typeof entry.path !== "string" || typeof entry.mode !== "string" || typeof entry.type !== "string" || typeof entry.sha !== "string") {
        throw new GithubVfsError("EIO", `tree ${treeish}: malformed entry`);
      }
    }
    return { truncated: listing.truncated === true, tree: listing.tree as TreeEntry[] };
  };

  const listInto = async (treeish: string, prefix: string[], isRoot: boolean): Promise<void> => {
    const recursive = await list(treeish, true, isRoot);
    if (!recursive.truncated) {
      for (const entry of recursive.tree) index.add([...prefix, ...entry.path.split("/")], entry);
      return;
    }
    const flat = await list(treeish, false, isRoot);
    for (const entry of flat.tree) index.add([...prefix, entry.path], entry);
    const children = flat.tree
      .filter((entry) => entry.type === "tree" && validName(entry.path))
      .sort((a, b) => compareUtf8(a.path, b.path));
    await Promise.all(children.map((child) => listInto(child.sha, [...prefix, child.path], false)));
  };

  await listInto(rootTreeish, [], true);
}
