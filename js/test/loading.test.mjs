import assert from "node:assert/strict";
import { setImmediate } from "node:timers/promises";
import { test } from "node:test";
import { BlobCache, GithubMount } from "../dist/index.js";
import { fakeFor, gitBlobSha, scenarioOptions } from "./helpers.mjs";

const path = "/README.md";
function gate() {
  let release;
  const promise = new Promise((resolve) => { release = resolve; });
  return { promise, release };
}

async function paused(options = {}, faults = [], pause = "raw") {
  const fake = fakeFor("basic", { faults });
  const start = gate();
  const finish = gate();
  const mount = await GithubMount.open({
    ...scenarioOptions("basic", options, fake),
    async fetch(url, init) {
      const result = fake.fetch(url, init);
      if (fake.requests.at(-1).kind === pause) {
        start.release(init.signal);
        await finish.promise;
      }
      return result;
    },
  });
  return { mount, fake, started: start.promise, resume: finish.release };
}

function read(mount, signal, name = path) {
  return mount.readAt(mount.open(name), 0, new Uint8Array(64), signal);
}

test("a cancelled owner or waiter leaves the other reader's fetch running", async () => {
  for (const owner of [true, false]) {
    const { mount, fake, started, resume } = await paused();
    const controller = new AbortController();
    const first = read(mount, owner ? controller.signal : undefined);
    const network = await started;
    const second = read(mount, owner ? undefined : controller.signal);
    controller.abort();
    await assert.rejects(owner ? first : second, { code: "EIO" });
    assert.equal(network.aborted, false);
    resume();
    assert.equal(await (owner ? second : first), 15);
    assert.equal(fake.counts.raw, 1);
  }
});

test("last caller abort cancels the transfer, and empty prefetch observes abort", async () => {
  const { mount, started, resume } = await paused();
  const controller = new AbortController();
  const first = read(mount, controller.signal);
  const network = await started;
  controller.abort();
  await assert.rejects(first, { code: "EIO" });
  assert.equal(network.aborted, true);
  await assert.rejects(mount.prefetch({ path: "/empty.txt", signal: controller.signal }), { name: "AbortError" });
  resume();
  await setImmediate();
  assert.equal(mount.cache.bytes, 0);
});

test("prefetch waits for a pending demand read and reports actual residency", async () => {
  const { mount, fake, started, resume } = await paused();
  const first = read(mount);
  await started;
  let done = false;
  const prefetched = mount.prefetch({ path }).then((report) => { done = true; return report; });
  await setImmediate();
  assert.equal(done, false);
  resume();
  assert.equal(await first, 15);
  assert.deepEqual(await prefetched, { files: 1, bytes: 15, failed: 0, remaining: 0 });
  assert.equal(read(mount), 15);
  assert.equal(fake.counts.raw, 1);
});

test("shared caches reuse successful requests but isolate failures across mounts", async () => {
  for (const fail of [false, true]) {
    const cache = new BlobCache();
    const { mount, started, resume } = await paused({ cache }, fail ? [{ kind: "raw", status: 403 }] : []);
    const fake = fakeFor("basic");
    const other = await GithubMount.open(scenarioOptions("basic", { cache }, fake));
    const first = read(mount);
    await started;
    const second = read(other);
    resume();
    if (fail) await assert.rejects(first, { code: "EACCES" });
    else assert.equal(await first, 15);
    assert.equal(await second, 15);
    assert.equal(fake.counts.raw, Number(fail));
  }
});

test("a queued GraphQL batch rechecks the cache at dispatch", async () => {
  const { mount, fake, started, resume } = await paused({
    token: "test", graphqlBatchFiles: 1, readaheadFiles: 0, concurrency: 1,
  }, [], "graphql");
  const job = mount.prefetch({ path: "/src" });
  await started;
  const second = read(mount, undefined, "/src/main.rs");
  resume();
  assert.equal(await second, 13);
  assert.deepEqual(await job, { files: 2, bytes: 27, failed: 0, remaining: 0 });
  assert.equal(fake.counts.graphql, 2);
});

test("a reader joins prefetch through required REST fallback", async () => {
  const { mount, fake, started, resume } = await paused({ token: "test" }, [{ kind: "graphql", status: 400 }], "blob");
  const job = mount.prefetch({ path });
  await started;
  const first = read(mount);
  resume();
  assert.equal(await first, 15);
  assert.equal((await job).remaining, 0);
  assert.equal(fake.counts.graphql, 1);
  assert.equal(fake.counts.blob, 1);
});

test("readahead checks the persistent store before sending aliases", async () => {
  const stored = Buffer.from("fn main() {}\n");
  const sha = gitBlobSha(stored);
  const fake = fakeFor("basic");
  let query;
  const mount = await GithubMount.open({
    ...scenarioOptions("basic", { token: "test", readaheadFiles: 1 }, fake),
    blobStore: { get: (oid) => oid === sha ? stored : null, put() {} },
    fetch(url, init) {
      if (init.body) query = JSON.parse(init.body).query;
      return fake.fetch(url, init);
    },
  });
  assert.equal(await read(mount, undefined, "/src/lib/mod.rs"), 14);
  assert.ok(!query.includes(sha));
  assert.equal(read(mount, undefined, "/src/main.rs"), 13);
});

test("queued prefetch keeps a joined GraphQL load alive when the original reader cancels", async () => {
  const { mount, fake, started, resume } = await paused({
    token: "test", graphqlBatchFiles: 1, readaheadFiles: 0, concurrency: 1,
  }, [], "graphql");
  const controller = new AbortController();
  const first = read(mount, controller.signal, "/src/lib/mod.rs");
  const network = await started;
  const job = mount.prefetch({ path: "/src" });
  controller.abort();
  await assert.rejects(first, { code: "EIO" });
  assert.equal(network.aborted, false);
  resume();
  assert.equal((await job).remaining, 0);
  assert.equal(fake.counts.graphql, 2);
  assert.equal(read(mount, undefined, "/src/lib/mod.rs"), 14);
});
