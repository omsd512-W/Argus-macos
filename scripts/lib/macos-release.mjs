// What a release of the macOS port is made of: its version in the files that
// name it, the names of its files and the manifest the in-app updater reads
// (src-gpui/src/updater.rs). `scripts/release-macos.mjs` does the work.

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
export const signedNotes = (version, date, notes) => JSON.stringify({ version, releases: [{ version, date, notes }] });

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
