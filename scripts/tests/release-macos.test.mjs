import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { archiveName, isPrerelease, isVersion, manifest, signedNotes, withVersion, workspacePackages } from "../lib/macos-release.mjs";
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

test("upstream's release workflow stays out of this repository", () => {
  const workflow = read(".github/workflows/release.yml");
  assert.match(workflow, /verify:\n\s+(#.*\n\s+)*name: Verify tag\n(\s+#.*\n)*\s+if: github\.repository == 'Ray-lea\/Argus'/);
});
