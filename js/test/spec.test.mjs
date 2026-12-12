// Runs every shared scenario in spec/scenarios against the fake GitHub.
import assert from "node:assert/strict";
import { describe, test } from "node:test";

import { GithubMount } from "../dist/index.js";
import { fakeFor, gitBlobSha, loadScenarioFiles, scenarioOptions } from "./helpers.mjs";

const OPEN_FLAGS = ["read", "write", "create", "createNew", "truncate", "append"];

async function expectErrno(promiseOrThunk, code, label) {
  let threw = false;
  try {
    await promiseOrThunk();
  } catch (error) {
    threw = true;
    assert.equal(error?.code, code, `${label}: expected ${code}, got ${error?.code} (${error?.message})`);
  }
  assert.ok(threw, `${label}: expected ${code}, but it succeeded`);
}

async function readAll(mount, path, chunk) {
  const handle = mount.open(path, { read: true });
  try {
    const parts = [];
    let offset = 0;
    for (;;) {
      const buffer = new Uint8Array(chunk);
      const count = await mount.readAt(handle, offset, buffer);
      if (count === 0) break;
      parts.push(buffer.subarray(0, count));
      offset += count;
    }
    return Buffer.concat(parts);
  } finally {
    mount.close(handle);
  }
}

async function readSpan(mount, path, offset, length) {
  const handle = mount.open(path, { read: true });
  try {
    const parts = [];
    let position = offset;
    let remaining = length;
    while (remaining > 0) {
      const buffer = new Uint8Array(remaining);
      const count = await mount.readAt(handle, position, buffer);
      if (count === 0) break;
      parts.push(buffer.subarray(0, count));
      position += count;
      remaining -= count;
    }
    return Buffer.concat(parts);
  } finally {
    mount.close(handle);
  }
}

function checkBytes(bytes, expect, label) {
  if (expect.len !== undefined) assert.equal(bytes.length, expect.len, `${label}: len`);
  if (expect.utf8 !== undefined) assert.equal(bytes.toString("utf8"), expect.utf8, `${label}: utf8`);
  if (expect.base64 !== undefined) assert.equal(bytes.toString("base64"), expect.base64, `${label}: base64`);
  if (expect.gitBlob !== undefined) assert.equal(gitBlobSha(bytes), expect.gitBlob, `${label}: gitBlob`);
}

async function runStep(mount, fake, step, label) {
  const run = async () => {
    switch (step.op) {
      case "stat":
        return mount.stat(step.path);
      case "readdir":
        return mount.readdir(step.path);
      case "read":
        return readAll(mount, step.path, step.chunk ?? 65536);
      case "readAt":
        return readSpan(mount, step.path, step.offset, step.length);
      case "open": {
        const mode = Object.fromEntries(OPEN_FLAGS.map((flag) => [flag, step.mode?.[flag] === true]));
        mount.close(mount.open(step.path, mode));
        return undefined;
      }
      case "mkdir":
      case "rmdir":
      case "unlink":
        return mount[step.op](step.path);
      case "rename":
        return mount.rename(step.from, step.to);
      case "prefetch":
        return mount.prefetch(step.options ?? {});
      case "requests":
        return undefined;
      default:
        throw new Error(`unknown op ${step.op}`);
    }
  };

  if (step.error) return expectErrno(run, step.error, label);
  const result = await run();
  switch (step.op) {
    case "stat":
      assert.deepEqual(result, step.expect, label);
      break;
    case "readdir":
      assert.deepEqual(result, step.expect, label);
      break;
    case "read":
    case "readAt":
      checkBytes(result, step.expect, label);
      break;
    case "prefetch":
      assert.deepEqual(result, step.expect, label);
      break;
    case "requests":
      for (const [kind, count] of Object.entries(step.expect)) {
        assert.equal(fake.counts[kind] ?? 0, count, `${label}: ${kind} requests (${JSON.stringify(fake.counts)})`);
      }
      break;
  }
}

for (const { file, scenarios } of loadScenarioFiles()) {
  describe(file, () => {
    for (const scenario of scenarios) {
      test(scenario.name, async () => {
        const fake = fakeFor(scenario.fixture, scenario.fake);
        const options = scenarioOptions(scenario.fixture, scenario.mount ?? {}, fake);
        if (scenario.open?.error) {
          await expectErrno(() => GithubMount.open(options), scenario.open.error, "open");
          for (const [kind, count] of Object.entries(scenario.open.requests ?? {})) assert.equal(fake.counts[kind], count);
          return;
        }
        const mount = await GithubMount.open(options);
        for (const [index, step] of (scenario.steps ?? []).entries()) {
          await runStep(mount, fake, step, `step ${index} (${step.op} ${step.path ?? ""})`);
        }
      });
    }
  });
}
