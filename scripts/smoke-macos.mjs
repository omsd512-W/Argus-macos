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
        f.key?.startsWith("processes.featured.") || f.key?.startsWith("components.tray.closeQuit.") ||
        f.key === "settings.about.links.website.title");
      assert.deepEqual(problems, [], id + " " + JSON.stringify(problems));
    }
  }
}

async function checkHistory() {
  // Draw the fixture so the hidden window has a hit target for the chart.
  await inspect({ page: "history", motion: "off", uiMotion: "off", pointerOutside: true });
  await audit("history");
  const plot = { x: 345, y: 256 };
  for (const type of ["move", "down", "up"]) await inspect({ mouse: { type, ...plot } });
  await audit("history-moment");
  const key = async stroke => (await inspect({ keys: [stroke] })).history;
  const first = await key("down");
  assert.ok(first.tableSelected && first.tableFocused);
  await audit("history-selected");
  const next = await key("down");
  assert.ok(next.tableSelected && next.tableSelected !== first.tableSelected);
  assert.equal((await key("up")).tableSelected, first.tableSelected);

  // A full-range chart has nowhere to pan. Narrow it around the pointer first.
  const span = ({ view }) => view[1] - view[0];
  const live = await key("end");
  assert.equal(live.follow, true);
  await audit("history-live");
  await inspect({ pinch: { ...plot, delta: 0, phase: "started" } });
  const zoom = (await inspect({ pinch: { ...plot, delta: 0.25 } })).history;
  await inspect({ pinch: { ...plot, delta: 0, phase: "ended" } });
  assert.ok(!zoom.follow && span(zoom) < span(live));
  const latest = await key("end");
  await audit("history-zoom");
  await inspect({ wheel: { ...plot, pixels: 0, phase: "started" } });
  const pan = (await inspect({ wheel: { ...plot, pixelsX: 100, pixels: 4 } })).history;
  await inspect({ wheel: { ...plot, pixels: 0, phase: "ended" } });
  assert.ok(!pan.follow && pan.view[0] < latest.view[0]);
  assert.equal(span(pan), span(latest));
  assert.equal((await key("end")).follow, true);
}

async function checkMouseExit() {
  await inspect({
    view: "list", query: "", details: "closed", pointerOutside: true,
    preference: { processSort: { key: "cpu", desc: true }, holdOrderOnHover: true },
  });
  await audit("list-before-hover");
  await inspect({ pointer: { at: "row:0", event: "hover" } });
  const held = await inspect({ sample: { set: { "/processes/3/cpu": 10 } } });
  assert.equal(held.processTree.heldOrder, true);
  assert.equal(held.processTree.titles[0], "Contoso");

  // AppKit reports an exit without a preceding move outside the window.
  const released = await inspect({ mouse: { type: "exit", x: -12, y: 250 }, passive: true });
  assert.equal(released.processTree.heldOrder, false);
  assert.equal(released.processTree.titles[0], "Finder");
  await audit("list-after-exit");
  const repainted = await inspect({ sample: { set: { "/processes/3/cpu": 3 } } });
  assert.equal(repainted.processTree.heldOrder, false);
  assert.equal(repainted.processTree.titles[0], "Contoso");
}

async function checkSignatures() {
  const load = file => JSON.parse(readFileSync(resolve(root, "locales/en-US", file), "utf8"));
  const { signature } = load("details.json");
  const { column, marks } = load("processes.json");
  const signer = "Example Inc.";
  const cases = [
    ["embedded", signature.verified],
    ["adHoc", signature.adHoc],
    ["unsigned", marks.unsigned],
    ["modified", signature.modified],
    ["unconfirmed", signature.unconfirmed],
  ];
  await inspect({ page: "processes", view: "list", details: "open", language: "en-US", query: "" });
  for (const [index, [state, expected]] of cases.entries()) {
    // Provide a signer even for invalid signatures. Only a verified one may be displayed.
    const row = {
      name: "Example" + index, path: "/Applications/Example.app/Contents/MacOS/Example",
      pid: 130 + index, createTime: 500 + index, architecture: "x64", elevated: true, signature: { state, signer },
    };
    await inspect({ sample: { set: { "/processes": [row], "/system/processCount": 1 } } });
    await inspect({ selectRow: 0 });
    const { lastCopy } = await inspect({ keys: ["cmd-shift-c"] });
    assert.ok(lastCopy.includes(column.signature.label) && lastCopy.includes(expected), state);
    assert.equal(lastCopy.includes(signer), state === "embedded", state);
  }
}

async function checkTreemapTargets(original) {
  // Use impossible PIDs in addition to the fixture's process-action guard.
  const processes = [
    { name: "Editor", cpu: 30, appId: "editor", listedApp: true },
    { name: "Editor Helper", cpu: 4, appId: "editor" },
    { name: "Worker", cpu: 3 },
    { name: "Tiny", cpu: 0.01 },
    { name: "IdleApp", cpu: 0, privateWs: 1024 ** 3 },
  ].map((process, index) => ({ pid: 3000000100 + index, createTime: 100 + index, ...process }));
  const replace = rows => inspect({ sample: { set: { "/processes": rows, "/system/processCount": rows.length } } });
  await inspect({
    view: "treemap", treemapMode: "cpu", query: "", details: "auto", pointerOutside: true,
    preference: { processSort: { key: "cpu", desc: true }, confirmEndProcess: true },
  });
  await replace(processes);
  await audit("treemap-targets");
  // End and the arrows skip the idle process and the one grouped in Other.
  assert.equal((await inspect({ keys: ["end"] })).selectedRow, "Worker");
  assert.equal((await inspect({ keys: ["shift-down"] })).selectedRow, "Worker");
  assert.equal((await inspect({ keys: ["cmd-backspace"] })).dialog.kind, "end");
  await inspect({ keys: ["escape"] });
  const vanished = await inspect({ sample: { set: { "/processes/2/cpu": 0 } } });
  assert.equal(vanished.selectedRow, null);
  assert.equal(vanished.details.shown, false);
  assert.equal((await inspect({ keys: ["cmd-backspace"] })).dialog, null);
  // A row visible on either panel is selectable until that panel is removed.
  await inspect({ treemapMode: "sideBySide" });
  assert.equal((await inspect({ keys: ["end"] })).selectedRow, "IdleApp");
  assert.equal((await inspect({ treemapMode: "cpu" })).selectedRow, null);
  await inspect({ query: "helper" });
  assert.equal((await inspect({ keys: ["end"] })).selectedRow, "Editor");
  await inspect({ query: "tiny" });
  assert.equal((await inspect({ keys: ["home", "down"] })).selectedRow, null);
  assert.equal((await inspect({ selectRow: 0 })).selectedRow, null);
  assert.equal((await inspect({ keys: ["cmd-backspace"] })).dialog, null);
  const revealed = await inspect({ preference: { revealProcess: { pid: processes[3].pid } } });
  assert.equal(revealed.processTree.view, "list");
  assert.equal(revealed.selectedRow, "Tiny");
  await inspect({ query: "", view: "list", details: "closed" });
  await replace(original);
}

async function checkLayouts() {
  const locales = resolve(root, "locales");
  const languages = readdirSync(locales).filter(tag => /^[a-z]{2}-[A-Z]{2}$/.test(tag));
  assert.ok(languages.includes("zh-CN") && languages.includes("en-US"));
  for (const language of languages) {
    const expected = JSON.parse(readFileSync(resolve(locales, language, "processes.json"), "utf8")).featured.title;
    for (const [fontSize, theme] of [[13, "light"], [20, "dark"]]) {
      const label = language + "-" + fontSize;
      await inspect({ page: "processes", view: "list", language, theme, fontSize, pointerOutside: true, query: "" });
      assert.equal((await inspect({ dialog: "featured" })).dialog.title, expected, label);
      await audit(label + "-featured");
      const { dialog, height } = await inspect({ passive: true });
      assert.ok(dialog.height > 0 && dialog.top >= 0 && dialog.top + dialog.height <= height + 1, label);
      await inspect({ dismiss: true });
      await inspect({ view: "treemap", treemapMode: "sideBySide" });
      await audit(label + "-treemap");
      await inspect({ page: "about" });
      await audit(label + "-about");
      await inspect({ dialog: "closeQuit", args: { desktop: true } });
      await audit(label + "-close-quit");
      await inspect({ dismiss: true });
      await inspect({ page: "settings", settingsSection: "language" });
      await audit(label + "-settings");
      await inspect({ formValues: { settingsSearch: "Rosetta" } });
      await audit(label + "-name-marks");
      const search = (await inspect({ passive: true })).sections.search.settings;
      assert.deepEqual(search.sections, ["language"], label);
      assert.equal(search.cards, 1, label);
    }
  }
}

try {
  await checkHistory();
  const processes = ["Contoso", "Contoso Helper", "Worker", "Finder"].map((name, i) => ({
    name, pid: i + 20, createTime: 100 + i, cpu: 6 - i, path: `/Applications/${name}.app/Contents/MacOS/${name}`,
    netReceived: 2048, netSent: 1024, privateWs: (4 - i) * 1024 ** 3,
  }));
  processes[0].appId = "20:100";
  processes[1].appId = "20:100";
  processes[0].listedApp = true;
  processes[2].commandLine = "Worker sync.js --port 4200";
  const list = await inspect({ page: "processes", view: "list", motion: "off", uiMotion: "off", details: "closed" });
  assert.equal(list.history.tableFocused, false);
  await checkSignatures();
  await inspect({ details: "closed" });
  await inspect({ sample: { set: { "/processes": processes, "/system/processCount": processes.length } } });
  const ids = async (query, preference) => (await inspect({ query, preference })).visibility.pids;
  assert.deepEqual(await ids("SYNC.JS"), [22]);
  assert.deepEqual(await ids("4200"), []);
  // Column totals include filtered rows and use the selected rate units.
  const processColumns = { selected: ["name", "net", "netReceived", "netSent"], autoWidth: true, fullWidth: false };
  for (const [netUnit, expected] of [
    ["bytes", ["12 KB/s", "8 KB/s", "4 KB/s"]],
    ["bits", ["98.3 Kbps", "65.5 Kbps", "32.8 Kbps"]],
  ]) {
    await ids("worker", { processColumns, netUnit });
    send({ inspectColumns: netUnit });
    const { totals } = (await waitFor("ui-process-columns", netUnit)).state;
    // macOS selects the decimal separator independently of the UI language.
    const rates = [totals.net, totals.netReceived, totals.netSent].map(value => value.replace(/[,٫]/, "."));
    assert.deepEqual(rates, expected);
  }
  await inspect({ preference: { netUnit: "bytes", processColumns: null } });
  assert.deepEqual(await ids("worker|finder"), [22, 23]);
  assert.deepEqual(await ids(" | | "), [20, 21, 22, 23]);
  assert.deepEqual(await ids("", { "processes.featured": ["contoso"], "processes.featuredOnly": true }), [20, 21]);
  assert.deepEqual(await ids("helper|finder"), [21]);
  assert.deepEqual(await ids("finder", { "processes.featuredOnly": false }), [23]);
  await inspect({ query: "", view: "apps", pointerOutside: true });
  await audit("process-list");
  const picked = await inspect({ keys: ["cmd-a"] });
  assert.equal(picked.pickedRows.length, 3);
  await inspect({ view: "treemap", treemapMode: "sideBySide" });
  await audit("treemap-side");
  const distribution = await inspect({ passive: true });
  assert.deepEqual(distribution.pickedRows, []);
  assert.equal(distribution.selectedRow, picked.selectedRow);
  assert.deepEqual((await inspect({ keys: ["cmd-a", "shift-down"] })).pickedRows, []);
  const { panel, blocks } = distribution.treemap;
  assert.ok(panel[0] > 0 && panel[1] > 0);
  assert.equal(blocks.cpu[0].title, "Contoso");
  assert.equal(blocks.cpu[0].members, 2);
  assert.equal(blocks.cpu[0].value, "11%");
  assert.equal(blocks.memory[0].title, "Contoso");
  assert.equal(blocks.memory[0].members, 2);
  await inspect({ hoverAnchor: "treemap-tile:cpu:0" });
  await audit("treemap-hover");
  assert.equal((await inspect({ passive: true })).treemap.card, "Contoso");
  assert.equal((await inspect({ clickAnchor: "treemap-tile:cpu:0" })).selectedRow, "Contoso");
  await inspect({ treemapMode: "stacked", query: "sync.js" });
  await audit("treemap-stacked");
  const stacked = await inspect({ passive: true });
  assert.ok(stacked.treemap.panel[0] > panel[0] && stacked.treemap.panel[1] < panel[1]);
  assert.equal(stacked.treemap.blocks.cpu[0].title, "Worker");
  assert.equal((await inspect({ treemapMode: "cpu" })).treemap.blocks.memory, undefined);
  assert.equal((await inspect({ treemapMode: "memory" })).treemap.blocks.cpu, undefined);
  await inspect({ view: "list", query: "finder" });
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
  await checkTreemapTargets(processes);
  await checkMouseExit();
  // The fixture records the picker request instead of opening a system sheet.
  const settings = JSON.parse(readFileSync(resolve(root, "locales/en-US/settings.json"), "utf8"));
  await inspect({ page: "settings", settingsSection: "data", pointerOutside: true });
  await audit("history-settings");
  await inspect({ formValues: { settingsSearch: settings.data.history.place.title } });
  await audit("history-place");
  const pickedFolder = await inspect({ clickAnchor: "history-change-dir" });
  assert.equal(pickedFolder.skippedRequest?.command, "pick_path");
  assert.deepEqual(pickedFolder.skippedRequest.args, { folder: true, history: true });
  await inspect({ formValues: { settingsSearch: "" } });
  // The fixture replaces the updater so a manual check never goes online.
  // Draw the hidden page to place the hit targets before clicking the button.
  await inspect({ page: "about", language: "en-US", data: { updates: { state: "idle" } } });
  await audit("about-update-check");
  assert.equal((await inspect({ clickAnchor: "about-check-update" })).skippedRequest?.command, "check_update");
  const status = settings.update.status;
  const checked = await inspect({ data: { updates: { state: "upToDate", checksEnded: 1 } } });
  assert.ok(checked.toasts.includes(status.upToDate), JSON.stringify(checked.toasts));
  await inspect({ data: { updates: { state: "ready", version: "9.9.9", checksEnded: 1 } } });
  await audit("about-update-ready");
  assert.equal((await inspect({ clickAnchor: "about-check-update" })).dialog?.kind, "update");
  await inspect({ dismiss: true, pointerOutside: true });
  // Exercise the desktop-monitor prompt without actually exiting or saving.
  const closeQuit = { dialog: "closeQuit", args: { desktop: true } };
  assert.equal((await inspect(closeQuit)).dialog?.kind, "closeQuit");
  await audit("close-quit-keep");
  const keep = await inspect({ keys: ["enter"] });
  assert.equal(keep.dialog, null);
  assert.equal(keep.skippedRequest?.command, "set_close_to_tray");
  assert.equal(keep.skippedRequest?.args.enabled, true);
  await inspect(closeQuit);
  await audit("close-quit-exit");
  assert.equal((await inspect({ clickAnchor: "close-quit-exit" })).skippedRequest?.command, "quit");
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
