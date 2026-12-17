import assert from "node:assert/strict";
import { existsSync, mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import { test } from "node:test";
import {
  archiveName, buildRelease, isPrerelease, isVersion, manifest, publishRelease,
  signedNotes, withVersion, workspacePackages,
} from "../lib/macos-release.mjs";
import { artifactOf } from "../lib/update-signature.mjs";

const read = (file) => readFileSync(new URL(`../../${file}`, import.meta.url), "utf8");

test("the version goes into every file that names it, and nowhere else", () => {
  const files = Object.fromEntries(
    ["Cargo.toml", "Cargo.lock", "package.json", "resources/app.json"].map((file) => [file, read(file)]),
  );
  const members = /^members = \[([^\]]*)\]/m.exec(files["Cargo.toml"])[1];
  const packages = workspacePackages([...members.matchAll(/"([^"]+)"/g)].map(([, folder]) => read(`${folder}/Cargo.toml`)));
  assert.ok(packages.includes("argus") && packages.includes("argus-core"));
  const changed = withVersion(files, packages, "9.8.7-mac.6");
  const count = (text) => text.split('"9.8.7-mac.6"').length - 1;
  assert.equal(count(changed["Cargo.lock"]), packages.length);
  for (const file of ["Cargo.toml", "package.json", "resources/app.json"]) assert.equal(count(changed[file]), 1, file);
  const before = JSON.parse(files["resources/app.json"]).version;
  assert.deepEqual(withVersion(changed, packages, before), files);
  assert.throws(() => withVersion(files, ["nothing"], "1.0.0"));
});

test("a prerelease is told from a release", () => {
  for (const version of ["0.8.8-mac.1", "1.0.0-rc.1"]) assert.ok(isVersion(version) && isPrerelease(version), version);
  assert.ok(isVersion("0.8.8") && !isPrerelease("0.8.8"));
  for (const version of ["", "v1.0.0", "1.0", "1.0.0-", "1.0.0-01", "1.0.0+build"]) assert.ok(!isVersion(version), version);
});

test("the manifest names the archive as the updater looks for it", () => {
  const text = signedNotes("1.2.3", "2026-12-14", "notes");
  const made = manifest({
    repository: "https://github.com/o/r",
    version: "1.2.3",
    published: "2026-12-14T00:00:00.000Z",
    signature: "s",
    notes: { text, signature: "n" },
  });
  assert.equal(archiveName("1.2.3"), "Argus_1.2.3_macos-arm64.zip");
  assert.equal(artifactOf(archiveName("1.2.3")), "macos-aarch64-application");
  assert.deepEqual(made.platforms, {
    "macos-aarch64": { signature: "s", url: "https://github.com/o/r/releases/download/v1.2.3/Argus_1.2.3_macos-arm64.zip" },
  });
  assert.deepEqual(JSON.parse(made.argus.releaseNotes).releases, [{ version: "1.2.3", date: "2026-12-14", notes: "notes" }]);
});

test("installed Mac clients can read the complete signed notes, counting UTF-8 and JSON escapes", () => {
  const encode = (text) => signedNotes("0.9.1", "2026-12-17", text);
  const room = 512 * 1024 - Buffer.byteLength(encode(""));
  const full = "字".repeat(Math.floor(room / 3)) + ".".repeat(room % 3);
  assert.equal(Buffer.byteLength(encode(full)), 512 * 1024);
  assert.throws(() => encode(full + "."), /512 KiB/);
  assert.throws(() => encode('"'.repeat(Math.ceil(room / 2) + 1)), /512 KiB/);
});

test("upstream's release workflow stays out of this repository", () => {
  const workflow = read(".github/workflows/release.yml");
  assert.match(workflow, /verify:\n\s+(#.*\n\s+)*name: Verify tag\n(\s+#.*\n)*\s+if: github\.repository == 'Ray-lea\/Argus'/);
});

test("updates use the same localized notes as the installed Mac version", () => {
  const releases = JSON.parse(read("resources/macos-releases.json"));
  const versions = new Set();
  for (const entry of releases) {
    assert.ok(isVersion(entry.version) && !versions.has(entry.version));
    versions.add(entry.version);
    const encoded = signedNotes(entry.version, entry.date, "fallback", releases);
    assert.deepEqual(JSON.parse(encoded).releases, [entry]);
    assert.ok(entry.notes.trim() && Object.keys(entry.translations).length === 13);
  }
  assert.throws(() => signedNotes("1.2.3", "", "", [{ version: "1.2.3", notes: "字".repeat(200000) }]), /512 KiB/);
});

for (const version of ["1.2.3-mac.1", "1.2.3"]) {
  test(`only the verified build of this commit and these notes can be published (${version})`, (t) => {
    const root = mkdtempSync(join(tmpdir(), "argus-release-test-"));
    t.after(() => rmSync(root, { recursive: true, force: true }));
    const output = join(root, version);
    const input = { version, commit: "a".repeat(40), notes: "Release A\n" };
    const zip = archiveName(version);
    const prepare = (dir) => {
      writeFileSync(join(dir, zip), "archive A");
      writeFileSync(join(dir, "latest.json"), "manifest A");
    };
    const verify = (dir) => {
      assert.equal(readFileSync(join(dir, zip), "utf8"), "archive A");
      assert.equal(readFileSync(join(dir, "latest.json"), "utf8"), "manifest A");
    };
    const fail = () => { throw Error("not verified"); };
    assert.throws(() => buildRelease(output, input, prepare, fail), /not verified/);
    assert.ok(!existsSync(output));
    buildRelease(output, input, prepare, (dir) => {
      assert.ok(!existsSync(output));
      verify(dir);
    });
    assert.throws(() => buildRelease(output, input, prepare, fail), /not verified/);
    verify(output);
    // An I/O failure at the last step leaves the prior build usable.
    const failInstall = (from, to) => {
      if (basename(from) === "release") throw Error("volume full");
      renameSync(from, to);
    };
    assert.throws(() => buildRelease(output, input, prepare, verify, failInstall), /volume full/);
    verify(output);
    let uploads = 0;
    const reject = (overrides = {}) => {
      assert.throws(() => publishRelease(output, { ...input, ...overrides }, () => { uploads++; }));
      assert.equal(uploads, 0);
    };
    reject({ commit: "b".repeat(40) });
    reject({ notes: "Release B" });
    reject({ notes: "Release A" }); // same trimmed text but different upload
    for (const file of [zip, "latest.json", "notes.md", "build.json"]) {
      const path = join(output, file);
      const before = readFileSync(path);
      rmSync(path);
      reject();
      writeFileSync(path, "another build");
      reject();
      writeFileSync(path, before);
    }
    let staged;
    publishRelease(output, input, (files, notes) => {
      uploads++;
      staged = files[0];
      assert.deepEqual(files.map((file) => basename(file)), isPrerelease(version) ? [zip] : [zip, "latest.json"]);
      // What is uploaded stays unchanged during another build.
      rmSync(output, { recursive: true });
      assert.equal(readFileSync(staged, "utf8"), "archive A");
      assert.equal(readFileSync(notes, "utf8"), input.notes);
      if (files.length > 1) assert.equal(readFileSync(files[1], "utf8"), "manifest A");
    });
    assert.equal(uploads, 1);
    assert.ok(!existsSync(staged));
    // If restoration also fails the previous batch remains where the
    // error says, outside the staging directory's automatic cleanup.
    buildRelease(output, input, prepare, verify);
    let previous;
    const failedRestore = (from, to) => {
      if (to === output) throw Error("volume full");
      previous = to;
      renameSync(from, to);
    };
    assert.throws(() => buildRelease(output, input, prepare, verify, failedRestore),
      (error) => error.message.includes(previous) && error.cause.message === "volume full");
    verify(previous);
  });
}
