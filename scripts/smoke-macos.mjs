// Exercise the native host on a Mac with a fixture and a private test identity.
// Usage: node scripts/smoke-macos.mjs [path/to/argus]
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtempSync, rmSync } from "node:fs";
import { resolve } from "node:path";
import { createInterface } from "node:readline";
import { t } from "./lib/console-language.mjs";

const root = resolve(import.meta.dirname, "..");
const executable = resolve(process.argv[2] ?? resolve(root, "target/debug/argus"));
const data = mkdtempSync("/private/tmp/argus-ui-");
const fixture = resolve(root, "tools/window-probe/fixtures/desktop.json");
const id = `dev.argus.taskmanager.test.ui-${process.pid}`;
const child = spawn(executable, ["--test", "--hidden", "--identifier", id, "--control-stdin", "--fixture", fixture,
  "--page", "processes", "--width", "640", "--height", "480"], {
  cwd: root, env: { ...process.env, ARGUS_TEST_DATA_ROOT: data, ARGUS_LOCALE: "en-US" }, stdio: ["pipe", "pipe", "inherit"],
});
const exit = once(child, "close");
const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
const send = (control) => child.stdin.write(JSON.stringify(control) + "\n");
let checks = 0;
async function waitFor(event, label) {
  const limit = setTimeout(() => child.kill(), 30000);
  try {
    for (;;) {
      const { value, done } = await lines.next();
      assert(!done, `no ${event} for ${label}`);
      if (!value.startsWith("{")) continue;
      const row = JSON.parse(value);
      if (row.event === event && row.label === label) return row;
    }
  } finally {
    clearTimeout(limit);
  }
}

async function inspect(control) {
  const label = `mac-${++checks}`;
  send(control);
  send({ settle: label, within: 5000 });
  assert.equal((await waitFor("ui-settled", label)).settled, true, label);
  send({ inspectLayout: label });
  return waitFor("ui-layout", label);
}

try {
  const processes = ["Contoso", "Contoso Helper", "Worker", "Finder"].map((name, i) => ({
    name, pid: i + 20, createTime: 100 + i, cpu: 6 - i, path: `/Applications/${name}.app/Contents/MacOS/${name}`,
  }));
  await inspect({ page: "processes", view: "list", motion: "off", uiMotion: "off", details: "closed" });
  await inspect({ sample: { set: { "/processes": processes, "/system/processCount": processes.length } } });
  const ids = async (query, preference) => (await inspect({ query, preference })).visibility.pids;
  assert.deepEqual(await ids("worker|finder"), [22, 23]);
  assert.deepEqual(await ids(" | | "), [20, 21, 22, 23]);
  assert.deepEqual(await ids("", { "processes.featured": ["contoso"], "processes.featuredOnly": true }), [20, 21]);
  assert.deepEqual(await ids("helper|finder"), [21]);
  assert.deepEqual(await ids("finder", { "processes.featuredOnly": false }), [23]);
  const selected = await inspect({ selectRow: 0 });
  assert.ok(selected.selectedRow);
  assert.deepEqual(selected.details, { mode: "closed", shown: false });
  const peek = await inspect({ preference: { openDetails: null } });
  assert.deepEqual(peek.details, { mode: "closed", shown: true });
  assert.equal((await inspect({ dialog: "featured" })).dialog.kind, "featured");
  await inspect({ dismiss: true });
  // Fixture mode suppresses all process actions. Use an impossible PID and a
  // fake birth time as well, including when testing immediate confirmation.
  const args = { name: "Contoso", members: [{ pid: 3000000000, createTime: 1 }] };
  assert.equal((await inspect({ dialog: "end", args })).dialog.kind, "end");
  await inspect({ dismiss: true });
  assert.equal((await inspect({ preference: { confirmEndProcess: false }, dialog: "endTree", args })).dialog, null);
  assert.equal((await inspect({ preference: { confirmEndProcess: true }, dialog: "endTree", args })).dialog.kind, "endTree");
  await inspect({ dismiss: true });
  const memory = await inspect({ page: "performance", deviceKind: "memory", preference: { memoryPage: "details" } });
  assert.equal(memory.performance.memoryPage, "details");
  assert.ok(memory.performance.named.includes("cpu"));
  const cpuName = async (hidden) => (await inspect({ preference: { perfDeviceNameHidden: { key: "cpu", hidden } } })).performance;
  assert.ok(!(await cpuName(true)).named.includes("cpu"));
  assert.ok((await cpuName(false)).named.includes("cpu"));
  const gpu = await inspect({ deviceKind: "gpu", preference: { gpuPage: "details", memoryPage: "overview" } });
  assert.equal(gpu.performance.gpuPage, "details");
  assert.equal(gpu.performance.memoryPage, "overview");
  for (const page of ["performance", "history", "services", "startup", "network", "components", "settings", "about", "processes"]) {
    assert.equal((await inspect({ page })).page, page);
  }
  send({ exit: true });
  const limit = setTimeout(() => child.kill(), 15000);
  try {
    assert.deepEqual(await exit, [0, null]);
  } finally {
    clearTimeout(limit);
  }
  console.log(t(`Mac 隐藏窗口检查通过，共 ${checks} 步`, `Mac hidden-window checks passed (${checks} steps)`));
} finally {
  if (child.exitCode === null && child.signalCode === null) child.kill();
  await exit;
  rmSync(data, { recursive: true, force: true });
}
