// Mounts a pinned public commit from github.com. Runs only with
// TINYSANDBOX_GITHUB_LIVE=1; uses GITHUB_TOKEN when set.
import assert from "node:assert/strict";
import { test } from "node:test";

import { GithubMount } from "../dist/index.js";

const live = process.env.TINYSANDBOX_GITHUB_LIVE === "1";
const COMMIT = "70e015b7f5792c50cbdf612970d8b06dfb2e420d";

test("mounts danthegoodman1/tinysandbox at a pinned commit", { skip: !live && "set TINYSANDBOX_GITHUB_LIVE=1" }, async () => {
  const errors = [];
  const mount = await GithubMount.open({
    owner: "danthegoodman1",
    repo: "tinysandbox",
    ref: COMMIT,
    token: process.env.GITHUB_TOKEN || undefined,
    onError: (error) => errors.push(error),
  });
  assert.equal(mount.commit, COMMIT);
  assert.deepEqual(mount.stat("/README.md"), { fileType: "file", len: 60711 });

  const names = mount.readdir("/src/vfs").map((entry) => entry.name);
  assert.deepEqual(names, ["conformance.rs", "local.rs", "mem.rs", "mod.rs", "mount.rs", "path.rs", "s3.rs"]);

  const { len } = mount.stat("/src/vfs/path.rs");
  const handle = mount.open("/src/vfs/path.rs", { read: true });
  const buffer = new Uint8Array(len);
  assert.equal(await mount.readAt(handle, 0, buffer), len);
  mount.close(handle);
  assert.match(new TextDecoder().decode(buffer), /pub\(crate\) const MAX_PATH_DEPTH: usize = 256;/);

  // With a token, the read above batched its neighbors through GraphQL.
  if (process.env.GITHUB_TOKEN) {
    const next = mount.open("/src/vfs/s3.rs", { read: true });
    const sync = mount.readAt(next, 0, new Uint8Array(16));
    assert.equal(typeof sync, "number", "readahead cached s3.rs");
  }
  assert.deepEqual(errors, []);
});
