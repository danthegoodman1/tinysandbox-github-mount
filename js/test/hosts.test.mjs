// Runs mounts inside the real tinysandbox hosts, served by the fake GitHub.
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";

import { createEngine } from "@tinysandbox/js-runtime";
import { Sandbox } from "@tinysandbox/tinysandbox";

import { GithubMount } from "../dist/index.js";
import { createFakeGithub } from "./fake-github.mjs";
import { buildFixture, fakeFor, scenarioOptions } from "./helpers.mjs";

const engine = await createEngine(await readFile(new URL(import.meta.resolve("@tinysandbox/js-runtime/quickjs.wasm"))));

const APP = {
  "app/index.js": [
    "const { add } = require('./lib/math.js');",
    "console.log('sum', add(2, 3));",
    "const text = await require('fs').promises.readFile('/app/data.txt', 'utf8');",
    "console.log('data', text.trim());",
    "",
  ].join("\n"),
  "app/lib/math.js": "exports.add = (a, b) => a + b;\n",
  "app/data.txt": "from github\n",
  "app/cold.js": [
    "try { require('./lib/math.js'); console.log('loaded'); }",
    "catch (error) { console.log('require', error.code); }",
    "",
  ].join("\n"),
};

async function openApp() {
  const github = createFakeGithub({ fixture: buildFixture(APP), name: "app" });
  const mount = await GithubMount.open(scenarioOptions("app", { token: "test-token", graphql: false }, github));
  return { github, mount };
}

test("js-runtime requires prefetched modules and awaits uncached reads", async () => {
  const { github, mount } = await openApp();
  assert.deepEqual(await mount.prefetch({ path: "/app/lib" }), { files: 1, bytes: 31, failed: 0, remaining: 0 });
  const result = await engine.runFile("/app/index.js", { vfs: mount.runtimeVfs(), cwd: "/app" });
  assert.equal(result.stderr, "");
  assert.equal(result.exitCode, 0);
  assert.equal(result.stdout, "sum 5\ndata from github\n");
  // math.js came from prefetch; index.js and data.txt loaded on demand.
  assert.equal(github.counts.blob, 3);
});

test("js-runtime require() of an uncached module reports EAGAIN", async () => {
  const { mount } = await openApp();
  const result = await engine.runFile("/app/cold.js", { vfs: mount.runtimeVfs(), cwd: "/app" });
  assert.equal(result.exitCode, 0);
  assert.equal(result.stdout, "require EAGAIN\n");
});

test("tinysandbox runs shell commands against a custom mount", async () => {
  const github = fakeFor("basic");
  const mount = await GithubMount.open(scenarioOptions("basic", { token: "test-token" }, github));
  const sandbox = new Sandbox({ mounts: { repo: { type: "custom", vfs: mount.sandboxVfs() } } });

  const cat = await sandbox.exec("cat /repo/README.md");
  assert.equal(cat.exitCode, 0, cat.stderr);
  assert.equal(cat.stdout, "# basic\n\nhello\n");

  const ls = await sandbox.exec("ls /repo/src");
  assert.equal(ls.stdout, "lib\nmain.rs\n");

  const grep = await sandbox.exec("grep -r hello /repo");
  assert.equal(grep.exitCode, 0, grep.stderr);
  assert.equal(grep.stdout, "/repo/README.md:hello\n");

  const link = await sandbox.exec("cd /repo && cat link");
  assert.equal(link.stdout, "README.md");

  const wc = await sandbox.exec("wc -c < /repo/data/large.txt");
  assert.equal(wc.stdout.trim(), "5000");

  const write = await sandbox.exec("echo x > /repo/new.txt");
  assert.notEqual(write.exitCode, 0);
  assert.match(write.stderr, /Permission denied/i);

  const rm = await sandbox.exec("rm /repo/README.md");
  assert.notEqual(rm.exitCode, 0);

  // grep -r read every file; GraphQL batches kept that to a few requests.
  assert.ok(github.counts.graphql <= 3, JSON.stringify(github.counts));
  assert.equal(github.counts.blob, 1, "only the binary blob falls back to REST");
});
