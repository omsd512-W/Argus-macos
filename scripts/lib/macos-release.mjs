// What a release of the macOS port is made of: its version in the files that
// name it, the names of its files and the manifest the in-app updater reads
// (src-gpui/src/updater.rs). `scripts/release-macos.mjs` does the work.

import { createHash } from "node:crypto";
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { t } from "./console-language.mjs";

const SEMVER =
  /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(-(0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*)(\.(0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*))*)?$/;

export const isVersion = (version) => SEMVER.test(version);

/** Only a version without this part is offered as an update. */
export const isPrerelease = (version) => version.includes("-");

export const archiveName = (version) => `Argus_${version}_macos-arm64.zip`;

/** The crates that take their version from the workspace, by their manifests. */
export const workspacePackages = (manifests) =>
  manifests.filter((text) => /^version\.workspace = true$/m.test(text)).map((text) => /^name = "([^"]+)"/m.exec(text)[1]);

const replace = (text, pattern, version, where) => {
  if (!pattern.test(text)) throw Error(`no version in ${where}`);
  return text.replace(pattern, (_, before, after) => `${before}${version}${after}`);
};

/**
 * The files that name the version, by path, with `version` in each. `packages`
 * are those `Cargo.lock` names with the workspace's version.
 */
export function withVersion(files, packages, version) {
  const json = /^( {2}"version": ")[^"]+(")/m;
  let lock = files["Cargo.lock"];
  for (const name of packages)
    lock = replace(lock, new RegExp(`(\\[\\[package\\]\\]\\nname = "${name}"\\nversion = ")[^"]+(")`), version, `Cargo.lock (${name})`);
  return {
    "Cargo.toml": replace(files["Cargo.toml"], /(\[workspace\.package\][^[]*?\nversion = ")[^"]+(")/, version, "Cargo.toml"),
    "Cargo.lock": lock,
    "package.json": replace(files["package.json"], json, version, "package.json"),
    "resources/app.json": replace(files["resources/app.json"], json, version, "resources/app.json"),
  };
}

/** The notes as the update dialog reads them once their signature passes. */
export function signedNotes(version, date, notes, entries = []) {
  // Installed Mac clients check the UTF-8 byte count after extracting the
  // signed JSON from the manifest (updater.rs, MAX_NOTES_BYTES).
  const localized = entries.find((entry) => entry.version === version);
  const text = JSON.stringify({ version, releases: [localized ?? { version, date, notes }] });
  if (Buffer.byteLength(text, "utf8") > 512 * 1024)
    throw Error(t("签名后的更新说明不能超过 512 KiB", "The signed release notes must not exceed 512 KiB"));
  return text;
}

/**
 * The manifest. `signature` is the archive's; `notes` is the exact text that
 * was signed, with its signature.
 */
export function manifest({ repository, version, published, signature, notes }) {
  return {
    version,
    pub_date: published,
    platforms: {
      "macos-aarch64": { signature, url: `${repository}/releases/download/v${version}/${archiveName(version)}` },
    },
    argus: { releaseNotes: notes.text, signature: notes.signature },
  };
}

const filesOf = (version) => [archiveName(version), "latest.json", "notes.md"];

// A local record of the exact batch checked by the freshly built application.
// Only the archive and (for stable releases) latest.json go to GitHub.
function receipt(dir, { version, commit }) {
  const sha256 = {};
  for (const file of filesOf(version))
    sha256[file] = createHash("sha256").update(readFileSync(join(dir, file))).digest("hex");
  return JSON.stringify({ version, commit, sha256 }, null, 2) + "\n";
}

function requireMatch(matches) {
  if (!matches)
    throw Error(t("发布文件、提交或说明与已验证的构建不符，请重新构建", "Release files, commit or notes differ from the verified build. Rebuild before publishing."));
}

/** Do not expose any of a batch until the entire build passes acceptance. */
export function buildRelease(output, input, prepare, verify, move = renameSync) {
  mkdirSync(dirname(output), { recursive: true });
  const work = mkdtempSync(join(dirname(output), ".build-"));
  const staged = join(work, "release");
  try {
    mkdirSync(staged);
    writeFileSync(join(staged, "notes.md"), input.notes);
    prepare(staged, work);
    const record = receipt(staged, input);
    verify(staged, work);
    requireMatch(receipt(staged, input) === record);
    writeFileSync(join(staged, "build.json"), record);
    // Even the last rename can fail. Keep the previous directory outside
    // work so that a failed rollback cannot remove the only usable build.
    const previous = existsSync(output) && `${work}-previous`;
    if (previous) move(output, previous);
    try {
      move(staged, output);
    } catch (error) {
      if (previous) {
        try {
          move(previous, output);
        } catch {
          throw Error(t(`交付失败，上一份构建保留在 ${previous}`, `Could not install build. Previous build kept in ${previous}`), { cause: error });
        }
      }
      throw error;
    }
    if (previous) rmSync(previous, { recursive: true, force: true });
  } finally {
    rmSync(work, { recursive: true, force: true });
  }
}

/** Snapshot first, then check and upload that same copy even if a new build starts. */
export function publishRelease(output, input, upload) {
  const { version, notes } = input;
  const snapshot = mkdtempSync(join(tmpdir(), "argus-publish-"));
  try {
    const record = readFileSync(join(output, "build.json"), "utf8");
    for (const file of filesOf(version)) copyFileSync(join(output, file), join(snapshot, file));
    const noteFile = join(snapshot, "notes.md");
    requireMatch(receipt(snapshot, input) === record && readFileSync(noteFile, "utf8") === notes);
    const artifacts = [join(snapshot, archiveName(version))];
    if (!isPrerelease(version)) artifacts.push(join(snapshot, "latest.json"));
    return upload(artifacts, noteFile);
  } finally {
    rmSync(snapshot, { recursive: true, force: true });
  }
}
