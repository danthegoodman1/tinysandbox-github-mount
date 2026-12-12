import { cacheState, LoadGroup, type BlobCache, type PendingLoad } from "./cache.js";
import { GithubVfsError, fail, readError } from "./errors.js";
import { HttpClient } from "./http.js";
import { resolveOptions, type GithubMountOptions, type ResolvedOptions } from "./options.js";
import { TreeIndex, type FileNode, type TreeEntry } from "./tree.js";
import { compareUtf8, encodeSegments, forEachLimited, gitBlobSha, isPromiseLike, pathComponents, utf8 } from "./util.js";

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
  /** Unique eligible blobs newly resident in memory when the call finishes. */
  files: number;
  /** Bytes of those files. */
  bytes: number;
  /** Distinct blob loads that failed. Evictions alone do not count. */
  failed: number;
  /** Eligible unique blobs absent from memory at return, including failures. */
  remaining: number;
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
const EMPTY_BLOB = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
const BLOB_FIELDS = "... on Blob { oid byteSize isBinary isTruncated text }";

function copyInto(bytes: Uint8Array, from: number, buffer: Uint8Array): number {
  const count = Math.min(buffer.length, bytes.length - from);
  if (count <= 0) return 0;
  buffer.set(bytes.subarray(from, from + count));
  return count;
}

interface Member {
  file: FileNode;
  load: PendingLoad;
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

    const bytes = state.bytes ?? cacheState(this.cache).get(file.sha);
    if (bytes !== undefined) {
      this.#checkSize(file.sha, file.len, bytes.length);
      state.bytes = bytes;
      return copyInto(bytes, offset, buffer);
    }
    return this.#loadSmall(file, signal).then(
      (loaded) => {
        this.#checkSize(file.sha, file.len, loaded.length);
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
    const signal = options.signal;
    signal?.throwIfAborted();
    const config = this.#options;
    const node = this.#tree.lookup(pathComponents(options.path ?? "/"));
    const max = Math.min(nonNegative(options.maxFileBytes ?? config.batchMaxFileBytes, "maxFileBytes"), config.largeFileBytes);
    const range = node.kind === "dir" ? this.#tree.files.slice(node.firstFile, node.endFile) : [node];
    const targets = new Map<string, { len: number; cached: boolean }>();
    const singles: FileNode[] = [];
    const batches: FileNode[][] = [];
    let batch: FileNode[] = [];
    let total = 0;
    for (const file of range) {
      if (!file.len || file.len > max) continue;
      const previous = targets.get(file.sha);
      if (previous) {
        this.#checkSize(file.sha, file.len, previous.len);
        continue;
      }
      const cached = this.cache.has(file.sha);
      targets.set(file.sha, { len: file.len, cached });
      if (cached) continue;
      if (!this.#batchable(file)) {
        singles.push(file);
        continue;
      }
      if (batch.length && (batch.length >= config.graphqlBatchFiles || total + file.len > config.graphqlBatchBytes)) {
        batches.push(batch);
        batch = [];
        total = 0;
      }
      batch.push(file);
      total += file.len;
    }
    if (batch.length) batches.push(batch);

    const fallback = new Set<Member>();
    const waiting: Promise<void>[] = [];
    const report = { files: 0, bytes: 0, failed: 0, remaining: 0 };
    const attempt = async (work: () => Promise<unknown>) => {
      try {
        await work();
      } catch {
        signal?.throwIfAborted();
        report.failed++;
      }
    };
    try {
      await forEachLimited(batches, Math.min(2, config.concurrency), async (files) => {
        signal?.throwIfAborted();
        const group = new LoadGroup();
        const owned: Member[] = [];
        for (const file of files) {
          const claim = cacheState(this.cache).claim(file.sha, this, group);
          if (claim.kind === "owner") owned.push({ file, load: claim.load });
          if (claim.kind === "wait") {
            // Subscribe now so cancellation of the first caller cannot discard
            // a load we still need. Retry released claims after our own batches.
            waiting.push(claim.load.wait(this, signal).then(
              (bytes) => { if (!bytes) singles.push(file); },
              () => { report.failed++; },
            ));
          }
        }
        if (!owned.length) return;
        await group.join(signal, async () => {
          try {
            const { missing } = await this.#fetchBatch(owned, group.signal);
            for (const member of missing) {
              if (signal?.aborted) member.load.resolve();
              else fallback.add(member);
            }
          } catch (error) {
            for (const { load } of owned) load.reject(error);
            throw error;
          }
        });
      });

      // Keep the claims through REST fallback. Resolve our own work before
      // joining other prefetches, so overlapping batches cannot wait in a cycle.
      const ordered = [...fallback].sort((a, b) => a.file.order - b.file.order);
      await forEachLimited(ordered, config.concurrency, async (member) => {
        signal?.throwIfAborted();
        fallback.delete(member);
        await attempt(() => this.#owned(member, signal, false, true));
      });
    } finally {
      for (const { load } of fallback) load.resolve();
    }
    await Promise.all(waiting);
    await forEachLimited(singles, config.concurrency, (file) => attempt(() => this.#loadSmall(file, signal, false)));
    signal?.throwIfAborted();
    for (const [sha, { len, cached }] of targets) {
      const size = cacheState(this.cache).lengthOf(sha);
      if (size === undefined) {
        report.remaining++;
        continue;
      }
      this.#checkSize(sha, len, size);
      if (!cached) {
        report.files++;
        report.bytes += len;
      }
    }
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

  // A cached or shared body may come from another tree.
  #checkSize(sha: string, expected: number, actual: number): void {
    if (expected === actual) return;
    const error = new GithubVfsError("EIO", `conflicting sizes for blob ${sha}`);
    this.#report(error);
    throw error;
  }

  get #useGraphql(): boolean {
    return this.#options.graphql && this.#http.hasToken;
  }

  #batchable(file: FileNode): boolean {
    return this.#useGraphql && file.len <= this.#options.batchMaxFileBytes && !this.#unbatchable.has(file.sha);
  }

  async #loadSmall(file: FileNode, signal?: AbortSignal, demand = true): Promise<Uint8Array> {
    for (;;) {
      signal?.throwIfAborted();
      const claim = cacheState(this.cache).claim(file.sha, this, new LoadGroup());
      if (claim.kind === "hit") return claim.bytes;
      if (claim.kind === "owner") return this.#owned({ file, load: claim.load }, signal, demand);
      const bytes = await claim.load.wait(this, signal);
      if (bytes) return bytes;
    }
  }

  #owned({ file, load }: Member, caller: AbortSignal | undefined, demand: boolean, fallback = false): Promise<Uint8Array> {
    const group = load.group;
    return group.join(caller, async () => {
      const signal = group.signal;
      const extras: Member[] = [];
      try {
        // Register speculative aliases before the first await.
        const batch = demand && this.#batchable(file);
        if (batch) {
          const state = cacheState(this.cache);
          let total = file.len;
          for (let i = file.order + 1; i < this.#tree.files.length && extras.length < this.#options.readaheadFiles; i++) {
            const next = this.#tree.files[i]!;
            if (!next.len || next.len > this.#options.largeFileBytes || !this.#batchable(next)) continue;
            if (state.has(next.sha) || state.loading(next.sha)) continue;
            if (total + next.len > this.#options.readaheadBytes) break;
            const claim = state.claim(next.sha, this, group);
            if (claim.kind === "owner") {
              extras.push({ file: next, load: claim.load });
              total += next.len;
            }
          }
        }
        const stored = fallback ? undefined : await this.#fromStore(file);
        signal.throwIfAborted();
        if (stored) {
          load.resolve(stored);
          return stored;
        }
        if (batch) {
          const { requested: bytes } = await this.#fetchBatch(extras, signal, file);
          for (const extra of extras) extra.load.resolve();
          extras.length = 0;
          signal.throwIfAborted();
          if (bytes) {
            load.resolve(bytes);
            return bytes;
          }
        }
        signal.throwIfAborted();
        const bytes = await this.#fetchSingle(file, signal);
        signal.throwIfAborted();
        load.resolve(bytes);
        return bytes;
      } catch (error) {
        load.reject(error);
        throw error;
      } finally {
        for (const extra of extras) extra.load.resolve();
      }
    });
  }

  /** Only network misses consume aliases. Publish neighbors before the requested body. */
  async #fetchBatch(members: Member[], signal: AbortSignal, requested?: FileNode) {
    const pending: Member[] = [];
    for (const member of members) {
      const stored = await this.#fromStore(member.file);
      signal.throwIfAborted();
      if (stored) member.load.resolve(stored);
      else pending.push(member);
    }
    const files = pending.map(({ file }) => file);
    if (requested) files.unshift(requested);
    const results = files.length ? await this.#graphqlFetch(files, signal) : new Map<string, Uint8Array>();
    signal.throwIfAborted();
    const missing: Member[] = [];
    for (const member of pending) {
      const bytes = results.get(member.file.sha);
      if (bytes) member.load.resolve(bytes);
      else missing.push(member);
    }
    for (const [sha, bytes] of results) {
      signal.throwIfAborted();
      await this.#toStore(sha, bytes);
    }
    return { missing, requested: requested && results.get(requested.sha) };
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
    const bytes = await this.#bodyRequest(file, undefined, signal);
    signal?.throwIfAborted();
    await this.#toStore(file.sha, bytes);
    return bytes;
  }

  #bodyRequest(file: FileNode, range: [number, number] | undefined, signal: AbortSignal | undefined): Promise<Uint8Array> {
    const options = this.#options;
    const headers: Record<string, string> = {};
    if (range) headers.Range = `bytes=${range[0]}-${range[1] - 1}`;
    const repo = `${encodeURIComponent(this.owner)}/${encodeURIComponent(this.repo)}`;
    if (this.#http.hasToken || options.rawBaseUrl === null) {
      headers.Accept = "application/vnd.github.raw";
      return this.#http.content({ kind: "blob", url: `${options.apiBaseUrl}/repos/${repo}/git/blobs/${file.sha}`, headers, signal }, file, range);
    }
    return this.#http.content({ kind: "raw", url: `${options.rawBaseUrl}/${repo}/${this.commit}/${encodeSegments(file.repoPath)}`, headers, signal }, file, range);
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
      (bytes) => {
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
      const stored = await store.get(file.sha);
      if (!stored) return undefined;
      const bytes = new Uint8Array(stored);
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
      await store.put(sha, bytes.slice());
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
  const isSubdir = options.subdir.length > 0;
  const rootTreeish = isSubdir ? `${commit}:${encodeSegments(options.subdir)}` : commit;

  const list = async (treeish: string, recursive: boolean, isRoot: boolean): Promise<TreeListing> => {
    let response;
    try {
      response = await http.send({
        kind: "tree",
        url: `${repoUrl(options)}/git/trees/${treeish}${recursive ? "?recursive=1" : ""}`,
        headers: { Accept: "application/vnd.github+json" },
        signal,
      });
    } catch (error) {
      if (error instanceof GithubVfsError && isRoot && (error.status === 404 || error.status === 422)) {
        const code = error.status === 422 && isSubdir ? "ENOTDIR" : "ENOENT";
        throw new GithubVfsError(code, error.message, { status: error.status, cause: error });
      }
      if (!isRoot && error instanceof GithubVfsError) {
        throw new GithubVfsError("EIO", error.message, { status: error.status, cause: error });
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
    if ((!recursive && listing.truncated) || (listing.truncated !== undefined && typeof listing.truncated !== "boolean")) {
      throw new GithubVfsError("EIO", `tree ${treeish}: incomplete listing`);
    }
    for (const entry of listing.tree as TreeEntry[]) {
      if (!entry || typeof entry.path !== "string" || typeof entry.mode !== "string" || typeof entry.type !== "string" || typeof entry.sha !== "string"
          || !SHA.test(entry.sha)) {
        throw new GithubVfsError("EIO", `tree ${treeish}: malformed entry`);
      }
      if (entry.type === "blob" && (!Number.isSafeInteger(entry.size) || entry.size! < 0
          || (entry.size === 0 && entry.sha !== EMPTY_BLOB))) {
        throw new GithubVfsError("EIO", `tree ${treeish}: invalid blob size`);
      }
    }
    return { truncated: listing.truncated === true, tree: listing.tree as TreeEntry[] };
  };

  type Job = { treeish: string; prefix: string[] };
  let pending: Job[] = [{ treeish: rootTreeish, prefix: [] }];
  while (pending.length) {
    const next: Job[] = [];
    await forEachLimited(pending, options.concurrency, async ({ treeish, prefix }) => {
      const isRoot = prefix.length === 0;
      let listing = await list(treeish, true, isRoot);
      if (!listing.truncated) {
        for (const entry of listing.tree) index.add([...prefix, ...entry.path.split("/")], entry);
        return;
      }
      listing = await list(treeish, false, isRoot);
      listing.tree.sort((a, b) => compareUtf8(a.path, b.path));
      for (const entry of listing.tree) {
        const path = [...prefix, entry.path];
        if (index.add(path, entry)) next.push({ treeish: entry.sha, prefix: path });
      }
    });
    pending = next;
  }
}
