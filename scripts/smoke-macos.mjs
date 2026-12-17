// Exercise the native host on a Mac with a fixture and a private test identity.
// Usage: node scripts/smoke-macos.mjs [path/to/argus] [--layout]
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { resolve } from "node:path";
import { createInterface } from "node:readline";
import { t } from "./lib/console-language.mjs";

const root = resolve(import.meta.dirname, "..");
const args = process.argv.slice(2);
const executable = resolve(args.find(arg => arg !== "--layout") ?? resolve(root, "target/debug/argus"));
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

async function audit(label) {
  // The first frame lays out the new view. Inspect the next one with its
  // measured bounds, like the window probe does after a visible view settles.
  for (const pass of ["measure", "check"]) {
    const id = label + "-" + pass;
    send({ inspectText: id });
    const frame = await waitFor("ui-text", id);
    assert.equal(frame.missing, 0, id);
    const main = frame.windows.find(w => w.main);
    assert.ok(main?.texts > 0, id);
    if (pass === "check") {
      const problems = main.findings.filter(f => f.kind !== "truncated" ||
        f.key?.startsWith("processes.featured.") || f.key === "settings.about.links.website.title");
      assert.deepEqual(problems, [], id + " " + JSON.stringify(problems));
    }
  }
}

async function checkLayouts() {
  const locales = resolve(root, "locales");
  const languages = readdirSync(locales).filter(tag => /^[a-z]{2}-[A-Z]{2}$/.test(tag));
  assert.ok(languages.includes("zh-CN") && languages.includes("en-US"));
  for (const language of languages) {
    const expected = JSON.parse(readFileSync(resolve(locales, language, "processes.json"), "utf8")).featured.title;
    for (const [fontSize, theme] of [[13, "light"], [20, "dark"]]) {
      const label = language + "-" + fontSize;
      await inspect({ page: "processes", language, theme, fontSize, pointerOutside: true, query: "" });
      assert.equal((await inspect({ dialog: "featured" })).dialog.title, expected, label);
      await audit(label + "-featured");
      const { dialog, height } = await inspect({ passive: true });
      assert.ok(dialog.height > 0 && dialog.top >= 0 && dialog.top + dialog.height <= height + 1, label);
      await inspect({ dismiss: true });
      await inspect({ page: "about" });
      await audit(label + "-about");
    }
  }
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
  const target = { name: "Contoso", members: [{ pid: 3000000000, createTime: 1 }] };
  assert.equal((await inspect({ dialog: "end", args: target })).dialog.kind, "end");
  await inspect({ dismiss: true });
  assert.equal((await inspect({ preference: { confirmEndProcess: false }, dialog: "endTree", args: target })).dialog, null);
  assert.equal((await inspect({ preference: { confirmEndProcess: true }, dialog: "endTree", args: target })).dialog.kind, "endTree");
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
  if (args.includes("--layout")) await checkLayouts();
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
