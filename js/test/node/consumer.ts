import { GithubMount } from "@tinysandbox/github";
import { Sandbox, type JsVfs } from "@tinysandbox/tinysandbox";

const mount = await GithubMount.open({ owner: "fixture", repo: "basic" });
const vfs: JsVfs = mount.sandboxVfs();
const sandbox = new Sandbox({ mounts: { repo: { type: "custom", vfs: mount.sandboxVfs() } } });
await sandbox.exec("cat /repo/README.md");
