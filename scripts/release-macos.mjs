// Releases of the macOS port, made on a Mac and published on its own
// repository. Upstream's releases (`pnpm release`, release.yml) are for
// Windows and have nothing to do with this.
//
//   node scripts/release-macos.mjs version <version>
//       Writes the version into the files that name it. Commit and push it.
//   node scripts/release-macos.mjs build <notes.md>
//       Builds Argus.app from a clean checkout, archives and signs it, and has
//       the new program check the result the way an installed one would.
//       Writes target/release/macos/<version>/. Publishes nothing.
//   node scripts/release-macos.mjs publish <notes.md>
//       Publishes what `build` made, on GitHub, at the commit checked out.
//
// A version with a prerelease part (1.2.3-mac.1) becomes a prerelease, which
// no installed copy is offered. Any other is the latest release and carries
// the manifest (latest.json) the in-app updater reads.
//
// The signing key comes from ARGUS_SIGNING_PRIVATE_KEY, or from the keychain
// of the Mac releases are made on. Its public key is in resources/app.json
// (`macosUpdater`); a copy installed with one key takes no update signed with
// another.
import { spawnSync } from "node:child_process";
import { readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { join, resolve } from "node:path";
import { bundle } from "./bundle-macos.mjs";
import { t } from "./lib/console-language.mjs";
import {
  archiveName,
  buildRelease,
  isPrerelease,
  isVersion,
  manifest,
  publishRelease,
  signedNotes,
  withVersion,
  workspacePackages,
} from "./lib/macos-release.mjs";

const root = resolve(import.meta.dirname, "..");
const REPOSITORY = "omsd512-W/Argus-macos";
const KEYCHAIN_ITEM = "argus-macos-update-signing";
const VERSION_FILES = ["Cargo.toml", "Cargo.lock", "package.json", "resources/app.json"];

const read = (file) => readFileSync(resolve(root, file), "utf8");

function run(program, args, options = {}) {
  const result = spawnSync(program, args, { cwd: root, encoding: "utf8", maxBuffer: 1 << 28, ...options });
  if (result.error) throw result.error;
  if (result.status !== 0)
    throw Error(`${program} ${args[0]} (${result.status}): ${(result.stderr || result.stdout || "").trim()}`);
  return (result.stdout ?? "").trim();
}

const git = (...args) => run("git", args);

function setVersion(version) {
  if (!isVersion(version ?? "")) throw Error(t(`不是有效的版本号：${version}`, `Not a version: ${version}`));
  const members = /^members = \[([^\]]*)\]/m.exec(read("Cargo.toml"))[1];
  const packages = workspacePackages([...members.matchAll(/"([^"]+)"/g)].map(([, folder]) => read(`${folder}/Cargo.toml`)));
  const files = Object.fromEntries(VERSION_FILES.map((file) => [file, read(file)]));
  for (const [file, text] of Object.entries(withVersion(files, packages, version))) writeFileSync(join(root, file), text);
  run("cargo", ["metadata", "--locked", "--offline", "--format-version", "1"]);
  console.log(t(`版本号已改为 ${version}`, `The version is now ${version}`));
}

/** Bind both the build and its publication to a clean checkout and the exact notes. */
function checkedOut(notesFile) {
  if (process.platform !== "darwin") throw Error(t("需要在 macOS 上运行", "This runs on macOS"));
  if (git("status", "--porcelain")) throw Error(t("工作区有未提交的改动", "The working tree has uncommitted changes"));
  const version = JSON.parse(read("resources/app.json")).version;
  if (!isVersion(version)) throw Error(t("版本号无效", "Invalid version"));
  const notes = notesFile && readFileSync(resolve(notesFile), "utf8");
  if (!notes?.trim()) throw Error(t("需要发布说明文件", "The release notes file is missing"));
  return { version, commit: git("rev-parse", "HEAD"), notes };
}

const outputOf = (version) => join(root, "target/release/macos", version);

function signingKey() {
  const given = process.env.ARGUS_SIGNING_PRIVATE_KEY;
  return given?.trim() ? given : run("security", ["find-generic-password", "-s", KEYCHAIN_ITEM, "-w"]);
}

/** Signs `file` for `version` and returns the signature. */
function sign(version, file, key) {
  run("target/debug/argus-update-signer", [version, file], { env: { ...process.env, ARGUS_SIGNING_PRIVATE_KEY: key } });
  const signature = readFileSync(`${file}.sig`, "utf8").trim();
  rmSync(`${file}.sig`);
  return signature;
}

function build(notesFile) {
  const input = checkedOut(notesFile);
  const { version, notes } = input;
  // Fail before preparing a build or requesting the signing key.
  const localized = JSON.parse(read("resources/macos-releases.json"));
  signedNotes(version, new Date().toISOString().slice(0, 10), notes.trim(), localized);
  run("cargo", ["build", "--locked", "-p", "argus-update-signer"]);
  const key = signingKey();
  // A release shows its version alone (build-support/build-version.rs).
  process.env.ARGUS_BUILD_METADATA = "";
  const app = bundle([]);

  const program = readFileSync(join(app, "Contents/MacOS/argus"));
  if (program.includes(homedir()))
    throw Error(t("程序中含有本机的用户文件夹路径", "The program holds the path of this user's folder"));

  const output = outputOf(version);
  buildRelease(output, input, (staged, temp) => {
    const archive = join(staged, archiveName(version));
    run("ditto", ["-c", "-k", "--norsrc", "--noextattr", "--noqtn", "--keepParent", app, archive]);
    const published = new Date().toISOString();
    const notesText = join(temp, "release-notes.json");
    writeFileSync(notesText, signedNotes(version, published.slice(0, 10), notes.trim(), localized));
    const described = manifest({
      repository: `https://github.com/${REPOSITORY}`,
      version,
      published,
      signature: sign(version, archive, key),
      notes: { text: readFileSync(notesText, "utf8"), signature: sign(version, notesText, key) },
    });
    const file = join(staged, "latest.json");
    writeFileSync(file, `${JSON.stringify(described, null, 2)}\n`);
  }, (staged, temp) => {
    const archive = join(staged, archiveName(version));
    // What a user gets: the archive unpacked, not the application built here.
    run("ditto", ["-x", "-k", archive, join(temp, "unpacked")]);
    const unpacked = join(temp, "unpacked/Argus.app");
    run("codesign", ["--verify", "--strict", unpacked]);
    const report = run(join(unpacked, "Contents/MacOS/argus"), ["--argus-verify-update", join(staged, "latest.json"), staged]);
    console.log(t(`新程序的核对结果：${report}`, `The new program's check: ${report}`));
    const current = checkedOut(notesFile);
    if (current.commit !== input.commit || current.notes !== notes)
      throw Error(t("构建期间提交或说明已更改", "Commit or notes changed during the build"));
  });
  const archive = join(output, archiveName(version));
  const size = (statSync(archive).size / 1e6).toFixed(1);
  console.log(t(`已生成 ${archive}（${size} MB）`, `Wrote ${archive} (${size} MB)`));
}

function publish(notesFile) {
  const input = checkedOut(notesFile);
  const { version, commit } = input;
  const prerelease = isPrerelease(version);
  const url = publishRelease(outputOf(version), input, (files, notes) => {
    if (run("gh", ["api", `repos/${REPOSITORY}/commits/main`, "--jq", ".sha"]) !== commit)
      throw Error(t("当前提交不是仓库 main 的最新提交", "The commit checked out is not the repository's main"));
    return run("gh", [
      "release",
      "create",
      `v${version}`,
      ...files,
      "--repo",
      REPOSITORY,
      "--target",
      commit,
      "--title",
      `Argus for Mac v${version}`,
      "--notes-file",
      notes,
      prerelease ? "--prerelease" : "--latest",
    ]);
  });
  console.log(t(`已发布：${url}`, `Published: ${url}`));
}

const [command, argument] = process.argv.slice(2);
const commands = { version: setVersion, build, publish };
try {
  if (!commands[command]) throw Error("release-macos.mjs version <version> | build <notes.md> | publish <notes.md>");
  commands[command](argument);
} catch (error) {
  console.error(`${t("[错误]", "[error]")} ${error.message}`);
  process.exit(1);
}
