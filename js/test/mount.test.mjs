import assert from "node:assert/strict";
import { test } from "node:test";

import { BlobCache, GithubMount, GithubVfsError } from "../dist/index.js";
import { createFakeGithub } from "./fake-github.mjs";
import { fakeFor, gitBlobSha, loadFixture, scenarioOptions } from "./helpers.mjs";

const TOKEN = "test-token";

async function openBasic(mount = {}, fake = {}) {
  const github = fakeFor("basic", fake);
  const vfs = await GithubMount.open(scenarioOptions("basic", mount, github));
  return { github, vfs };
}

function isThenable(value) {
  return typeof value?.then === "function";
}

test("concurrent reads of one blob share one request", async () => {
  const { github, vfs } = await openBasic({ token: TOKEN, graphql: false });
  const a = vfs.open("/README.md", { read: true });
  const b = vfs.open("/README.md", { read: true });
  const bufA = new Uint8Array(64);
  const bufB = new Uint8Array(64);
  const [countA, countB] = await Promise.all([vfs.readAt(a, 0, bufA), vfs.readAt(b, 0, bufB)]);
  assert.equal(countA, 15);
  assert.equal(countB, 15);
  assert.equal(github.counts.blob, 1);
});

test("concurrent reads of a readahead blob wait for its batch", async () => {
  const { github, vfs } = await openBasic({ token: TOKEN });
  const a = vfs.open("/README.md", { read: true });
  const b = vfs.open("/docs/guide.md", { read: true });
  const first = vfs.readAt(a, 0, new Uint8Array(64));
  const second = vfs.readAt(b, 0, new Uint8Array(64));
  assert.deepEqual(await Promise.all([first, second]), [15, 6]);
  assert.equal(github.counts.graphql, 1);
  assert.equal(github.counts.blob, 0);
});

test("closed and unknown handles are EBADF; writes are EBADF", async () => {
  const { vfs } = await openBasic({ token: TOKEN });
  const handle = vfs.open("/README.md", { read: true });
  assert.throws(() => vfs.writeAt(handle, 0, new Uint8Array(1)), { code: "EBADF" });
  assert.throws(() => vfs.truncate(handle, 0), { code: "EBADF" });
  vfs.close(handle);
  assert.throws(() => vfs.readAt(handle, 0, new Uint8Array(1)), { code: "EBADF" });
  assert.throws(() => vfs.close(handle), { code: "EBADF" });
  assert.throws(() => vfs.readAt(12345, 0, new Uint8Array(1)), { code: "EBADF" });
  assert.throws(() => vfs.writeAt(12345, 0, new Uint8Array(1)), { code: "EBADF" });
});

test("metadata and cached reads answer synchronously", async () => {
  const { vfs } = await openBasic({ token: TOKEN, graphql: false });
  assert.ok(!isThenable(vfs.stat("/README.md")));
  assert.ok(!isThenable(vfs.readdir("/")));
  const handle = vfs.open("/README.md", { read: true });
  assert.equal(typeof handle, "number");
  const miss = vfs.readAt(handle, 0, new Uint8Array(4));
  assert.ok(isThenable(miss), "an uncached read returns a promise");
  assert.equal(await miss, 4);
  const hit = vfs.readAt(handle, 4, new Uint8Array(4));
  assert.equal(hit, 4, "a cached read returns the count directly");
  const other = vfs.open("/README.md", { read: true });
  assert.equal(vfs.readAt(other, 0, new Uint8Array(64)), 15, "a new handle on a cached blob reads synchronously");
  assert.equal(vfs.readAt(other, 100, new Uint8Array(4)), 0);
  assert.equal(vfs.close(other), undefined);
  const runtime = vfs.runtimeVfs();
  assert.ok(!isThenable(runtime.stat("/README.md")));
  const runtimeHandle = runtime.open("/README.md", { read: true, write: false, create: false, createNew: false, truncate: false, append: false });
  assert.equal(runtime.readAt(runtimeHandle, 0, new Uint8Array(2)), 2);
});

test("a large file's window answers synchronously", async () => {
  const { vfs } = await openBasic({ token: TOKEN, largeFileBytes: 1000, rangeChunkBytes: 1024 });
  const handle = vfs.open("/data/large.txt", { read: true });
  assert.equal(await vfs.readAt(handle, 0, new Uint8Array(10)), 10);
  assert.equal(vfs.readAt(handle, 10, new Uint8Array(10)), 10);
});

test("mounts sharing a BlobCache reuse each other's blobs", async () => {
  const cache = new BlobCache({ maxBytes: 1 << 20 });
  const first = await openBasic({ token: TOKEN, graphql: false, cache });
  const second = await openBasic({ token: TOKEN, graphql: false, cache });
  assert.equal(first.vfs.cache, second.vfs.cache);
  const a = first.vfs.open("/README.md", { read: true });
  await first.vfs.readAt(a, 0, new Uint8Array(64));
  const b = second.vfs.open("/README.md", { read: true });
  assert.equal(second.vfs.readAt(b, 0, new Uint8Array(64)), 15);
  assert.equal(first.github.counts.blob, 1);
  assert.equal(second.github.counts.blob, 0);
});

test("BlobCache verifies seeds, owns its bytes and evicts the least recently used blob", async () => {
  const cache = new BlobCache({ maxBytes: 10 });
  const [a, b, c, large] = ["aaaa", "bbbb", "cccc", "01234567890"].map((s) => Buffer.from(s));
  const sha = gitBlobSha(a);
  const seed = cache.set(sha, a);
  a.fill(0);
  await seed;
  await assert.rejects(cache.set(sha, b), { code: "EIO" });
  await cache.set(gitBlobSha(b), b);
  cache.get(sha).fill(0);
  await cache.set(gitBlobSha(c), c);
  assert.equal(Buffer.from(cache.get(sha)).toString(), "aaaa");
  assert.ok(!cache.has(gitBlobSha(b)));
  assert.ok(cache.has(gitBlobSha(c)));
  await cache.set(gitBlobSha(large), large);
  assert.equal(cache.bytes, 8);
});

test("store callbacks cannot modify the verified bytes held by a handle", async () => {
  for (const hit of [true, false]) {
    const stored = Buffer.from("# basic\n\nhello\n");
    const blobStore = { get: () => hit ? stored : null, put: (_, bytes) => bytes.fill(0) };
    const { vfs } = await openBasic({ blobStore });
    const handle = vfs.open("/README.md");
    const buffer = new Uint8Array(15);
    await vfs.readAt(handle, 0, buffer);
    stored.fill(0);
    assert.equal(vfs.readAt(handle, 0, buffer), 15);
    assert.equal(Buffer.from(buffer).toString(), "# basic\n\nhello\n");
  }
});

test("a bad range leaves the handle retryable and a CORS-hidden header permits a length check", async () => {
  const fake = fakeFor("basic");
  let attempt = 0;
  const vfs = await GithubMount.open({
    ...scenarioOptions("basic", { largeFileBytes: 10, rangeChunkBytes: 5 }, fake),
    async fetch(url, init) {
      if (!init.headers.Range) return fake.fetch(url, init);
      const response = new Response("hello", { status: 206 });
      if (++attempt === 2) Object.defineProperty(response, "type", { value: "cors" });
      return response;
    },
  });
  const h = vfs.open("/README.md");
  const buf = new Uint8Array(5);
  await assert.rejects(vfs.readAt(h, 9, buf), { code: "EIO" });
  assert.equal(await vfs.readAt(h, 9, buf), 5);
  assert.equal(vfs.readAt(h, 9, buf), 5);
  assert.equal(attempt, 2);
});

test("a blob store is read before the network and written after a fetch", async () => {
  const stored = new Map();
  const gets = [];
  const blobStore = {
    get(sha) {
      gets.push(sha);
      return stored.get(sha);
    },
    async put(sha, bytes) {
      stored.set(sha, bytes);
    },
  };
  const first = await openBasic({ token: TOKEN, graphql: false, blobStore });
  const handle = first.vfs.open("/README.md", { read: true });
  await first.vfs.readAt(handle, 0, new Uint8Array(64));
  assert.equal(first.github.counts.blob, 1);
  assert.equal(stored.size, 1);

  const second = await openBasic({ token: TOKEN, graphql: false, blobStore });
  const again = second.vfs.open("/README.md", { read: true });
  const buffer = new Uint8Array(64);
  assert.equal(await second.vfs.readAt(again, 0, buffer), 15);
  assert.equal(Buffer.from(buffer.subarray(0, 15)).toString(), "# basic\n\nhello\n");
  assert.equal(second.github.counts.blob, 0);
  assert.equal(gets.length, 2);

  // A corrupt store entry is ignored and replaced from the network.
  stored.set([...stored.keys()][0], new TextEncoder().encode("# basic\n\nHELLO\n"));
  const errors = [];
  const third = await openBasic({ token: TOKEN, graphql: false, blobStore, onError: (error) => errors.push(error) });
  const h3 = third.vfs.open("/README.md", { read: true });
  assert.equal(await third.vfs.readAt(h3, 0, new Uint8Array(64)), 15);
  assert.equal(third.github.counts.blob, 1);
  assert.ok(errors.some((error) => /integrity/.test(error.message)));
});

test("prefetch fills from the blob store first", async () => {
  const stored = new Map();
  const blobStore = { get: (sha) => stored.get(sha), put: (sha, bytes) => void stored.set(sha, bytes) };
  const first = await openBasic({ token: TOKEN, graphql: false, blobStore });
  assert.deepEqual(await first.vfs.prefetch({ path: "/src" }), { files: 2, bytes: 27, failed: 0, remaining: 0 });
  const second = await openBasic({ token: TOKEN, graphql: false, blobStore });
  assert.deepEqual(await second.vfs.prefetch({ path: "/src" }), { files: 2, bytes: 27, failed: 0, remaining: 0 });
  assert.equal(second.github.counts.blob, 0);
});

test("a token function supplies the token for every request", async () => {
  let calls = 0;
  const token = async () => {
    calls++;
    return TOKEN;
  };
  const { github, vfs } = await openBasic({ token, graphql: false }, { private: true, token: TOKEN });
  const handle = vfs.open("/README.md", { read: true });
  assert.equal(await vfs.readAt(handle, 0, new Uint8Array(64)), 15);
  assert.equal(calls, 3);
  assert.equal(github.counts.raw, 0);
});

test("requests carry the headers the spec names", async () => {
  const { github, vfs } = await openBasic({ token: TOKEN, readaheadFiles: 0 });
  await vfs.readAt(vfs.open("/README.md", { read: true }), 0, new Uint8Array(64));
  await vfs.readAt(vfs.open("/assets/logo.bin", { read: true }), 0, new Uint8Array(64));
  const byKind = {};
  for (const request of github.requests) (byKind[request.kind] ??= []).push(request);
  for (const kind of ["resolve", "tree", "blob"]) {
    for (const request of byKind[kind]) {
      assert.equal(request.headers["x-github-api-version"], "2026-03-10", kind);
      assert.equal(request.headers.authorization, `Bearer ${TOKEN}`, kind);
    }
  }
  assert.equal(byKind.resolve[0].url, "https://api.github.test/repos/fixture/basic/commits/HEAD");
  assert.equal(byKind.tree[0].url, "https://api.github.test/repos/fixture/basic/git/trees/df0c96712a82f809ea6a70a6af30aa30a1f06bdc?recursive=1");
  const graphql = byKind.graphql[0];
  assert.equal(graphql.method, "POST");
  assert.equal(graphql.headers.authorization, `Bearer ${TOKEN}`);
  assert.equal(graphql.headers["content-type"], "application/json");
  assert.equal(graphql.headers["x-github-api-version"], undefined);

  const anonymous = await openBasic({ subdir: "src" });
  await anonymous.vfs.readAt(anonymous.vfs.open("/lib/mod.rs", { read: true }), 0, new Uint8Array(64));
  const raw = anonymous.github.requests.find((request) => request.kind === "raw");
  assert.equal(raw.url, "https://raw.github.test/fixture/basic/df0c96712a82f809ea6a70a6af30aa30a1f06bdc/src/lib/mod.rs");
  assert.equal(raw.headers.authorization, undefined);
  assert.equal(raw.headers["x-github-api-version"], undefined);
  const tree = anonymous.github.requests.find((request) => request.kind === "tree");
  assert.equal(tree.url, "https://api.github.test/repos/fixture/basic/git/trees/df0c96712a82f809ea6a70a6af30aa30a1f06bdc:src?recursive=1");
});

test("path segments are percent-encoded", async () => {
  const { github, vfs } = await openBasic({});
  await vfs.readAt(vfs.open("/ünï cødé.txt", { read: true }), 0, new Uint8Array(64));
  const raw = github.requests.find((request) => request.kind === "raw");
  assert.ok(raw.url.endsWith("/%C3%BCn%C3%AF%20c%C3%B8d%C3%A9.txt"), raw.url);
});

test("GHES base URLs derive GraphQL and disable raw reads", async () => {
  const apiBaseUrl = "https://ghe.example/api/v3";
  const github = createFakeGithub({
    fixture: loadFixture("basic"),
    name: "basic",
    apiBaseUrl,
    graphqlUrl: "https://ghe.example/api/graphql",
    rawBaseUrl: "https://ghe.example/raw",
  });
  const withToken = await GithubMount.open({ owner: "fixture", repo: "basic", token: TOKEN, apiBaseUrl, fetch: github.fetch, readaheadFiles: 0 });
  await withToken.readAt(withToken.open("/README.md", { read: true }), 0, new Uint8Array(64));
  assert.equal(github.counts.graphql, 1);
  assert.equal(github.counts.blob, 0);

  const anonymous = await GithubMount.open({ owner: "fixture", repo: "basic", apiBaseUrl: `${apiBaseUrl}/`, fetch: github.fetch });
  await anonymous.readAt(anonymous.open("/src/main.rs", { read: true }), 0, new Uint8Array(64));
  assert.equal(github.counts.raw, 0);
  assert.equal(github.counts.blob, 1);
});

test("the default API base URL reads anonymous blobs from raw.githubusercontent.com", async () => {
  const github = createFakeGithub({
    fixture: loadFixture("basic"),
    name: "basic",
    apiBaseUrl: "https://api.github.com",
    graphqlUrl: "https://api.github.com/graphql",
    rawBaseUrl: "https://raw.githubusercontent.com",
  });
  const vfs = await GithubMount.open({ owner: "fixture", repo: "basic", fetch: github.fetch });
  await vfs.readAt(vfs.open("/README.md", { read: true }), 0, new Uint8Array(64));
  assert.equal(github.counts.raw, 1);
  assert.ok(github.requests.at(-1).url.startsWith("https://raw.githubusercontent.com/fixture/basic/"));
});

test("errors carry the errno, status, and HTTP detail, and reach onError", async () => {
  const errors = [];
  const github = fakeFor("basic");
  const error = await GithubMount.open(scenarioOptions("basic", { ref: "nope", onError: (e) => errors.push(e) }, github)).catch((e) => e);
  assert.ok(error instanceof GithubVfsError);
  assert.equal(error.code, "ENOENT");
  assert.equal(error.status, 422);
  assert.match(error.message, /422/);
  assert.equal(errors.length, 1);
  assert.equal(errors[0].status, 422);
});

test("invalid options fail with EINVAL", async () => {
  await assert.rejects(() => GithubMount.open({ owner: "", repo: "x" }), { code: "EINVAL" });
  await assert.rejects(() => GithubMount.open({ owner: "o", repo: "r", concurrency: 0 }), { code: "EINVAL" });
  await assert.rejects(() => GithubMount.open({ owner: "o", repo: "r", subdir: "../x" }), { code: "EINVAL" });
});

test("an aborted open rejects", async () => {
  const github = fakeFor("basic");
  const controller = new AbortController();
  controller.abort();
  await assert.rejects(() => GithubMount.open({ ...scenarioOptions("basic", {}, github), signal: controller.signal }), { code: "EIO" });
});

test("sandboxVfs answers request objects", async () => {
  const { vfs } = await openBasic({ token: TOKEN, graphql: false });
  const sandbox = vfs.sandboxVfs();
  assert.deepEqual(sandbox.stat({ path: "/README.md" }), { fileType: "file", len: 15 });
  assert.deepEqual(sandbox.readdir({ path: "/src" }), [
    { name: "lib", fileType: "directory", len: 0 },
    { name: "main.rs", fileType: "file", len: 13 },
  ]);
  const handle = sandbox.open({ path: "/README.md", mode: { read: true } });
  const data = await sandbox.readAt({ handle, offset: 2, len: 5 });
  assert.ok(Buffer.isBuffer(data));
  assert.equal(data.toString(), "basic");
  const cached = sandbox.readAt({ handle, offset: 0, len: 1 });
  assert.ok(Buffer.isBuffer(cached), "a cached read returns a Buffer directly");
  assert.throws(() => sandbox.writeAt({ handle, offset: 0, data: Buffer.from("x") }), { code: "EBADF" });
  assert.throws(() => sandbox.mkdir({ path: "/x" }), { code: "EACCES" });
  sandbox.close({ handle });
  assert.throws(() => sandbox.close({ handle }), { code: "EBADF" });
});

test("a disconnected response body retries, but abort during backoff stops the transfer", async () => {
  for (const abort of [false, true]) {
    const fake = fakeFor("basic");
    const controller = new AbortController();
    const errors = [];
    let attempts = 0;
    const mount = await GithubMount.open({
      ...scenarioOptions("basic", {}, fake),
      retryBaseDelayMs: abort ? 1000 : 0,
      onError: (e) => errors.push(e),
      fetch(url, init) {
        if (url.includes("raw.github.test") && ++attempts === 1) {
          if (abort) setImmediate(() => controller.abort());
          return new Response(new ReadableStream({ start(c) { c.error(new Error("stream closed")); } }));
        }
        return fake.fetch(url, init);
      },
    });
    const read = mount.readAt(mount.open("/README.md"), 0, new Uint8Array(15), controller.signal);
    if (abort) await assert.rejects(read, { code: "EIO" });
    else assert.equal(await read, 15);
    assert.equal(attempts, abort ? 1 : 2);
    assert.equal(errors.length, abort ? 1 : 0);
  }
});
