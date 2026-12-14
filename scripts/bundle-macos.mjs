// Build Argus for macOS and package it as Argus.app:
//
//   node scripts/bundle-macos.mjs [--skip-build] [--identity <signing identity>]
//
// Writes target/release/bundle/Argus.app, for Apple silicon. Without an
// identity the application is signed ad hoc, which runs on the Mac that built
// it; macOS refuses such an application once it has been downloaded. No
// application is launched here.
import { spawnSync } from "node:child_process";
import { copyFileSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { t } from "./lib/console-language.mjs";

const root = resolve(import.meta.dirname, "..");
const TARGET = "aarch64-apple-darwin";
const MINIMUM_SYSTEM = "13.0";
/** How macOS names the languages whose region alone does not name the script. */
const APPLE_LANGUAGES = { "zh-CN": "zh-Hans", "zh-TW": "zh-Hant" };

/** The `.lproj` style names of the interface languages, the development language first. */
export function bundleLanguages(tags) {
  const names = tags.map((tag) => APPLE_LANGUAGES[tag] ?? (tag === "pt-BR" ? tag : tag.split("-")[0]));
  return [...new Set(["en", ...names.sort()])];
}

const escape = (text) =>
  String(text).replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;");

function plistValue(value) {
  if (typeof value === "boolean") return value ? "<true/>" : "<false/>";
  if (Array.isArray(value)) return `<array>${value.map(plistValue).join("")}</array>`;
  return `<string>${escape(value)}</string>`;
}

/** `Info.plist`; `build` is the number of commits, which orders builds of one version. */
export function infoPlist(metadata, { build, languages }) {
  const entries = {
    CFBundleInfoDictionaryVersion: "6.0",
    CFBundlePackageType: "APPL",
    CFBundleName: metadata.productName,
    CFBundleDisplayName: metadata.productName,
    CFBundleIdentifier: metadata.identifier,
    CFBundleExecutable: "argus",
    CFBundleIconFile: "icon",
    CFBundleShortVersionString: metadata.version.split(/[-+]/)[0],
    CFBundleVersion: String(build),
    CFBundleDevelopmentRegion: "en",
    CFBundleLocalizations: languages,
    // The names of other applications are read in the user's language, also
    // in one the interface has no translation for.
    CFBundleAllowMixedLocalizations: true,
    LSMinimumSystemVersion: MINIMUM_SYSTEM,
    LSApplicationCategoryType: "public.app-category.utilities",
    NSHighResolutionCapable: true,
    NSHumanReadableCopyright: metadata.copyright,
  };
  const body = Object.entries(entries).map(([key, value]) => `  <key>${key}</key>${plistValue(value)}`);
  return [
    '<?xml version="1.0" encoding="UTF-8"?>',
    '<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">',
    '<plist version="1.0">',
    "<dict>",
    ...body,
    "</dict>",
    "</plist>",
    "",
  ].join("\n");
}

/** The logo on the grid macOS draws application icons on: a tile of 824 in 1024. */
export function iconCanvas(svg) {
  const tile = 928; // of 1024, in resources/logo.svg
  const side = (tile * 1024) / 824;
  const inset = (1024 - side) / 2;
  const box = [inset, inset, side, side].map((n) => n.toFixed(2)).join(" ");
  const placed = svg.replace('viewBox="0 0 1024 1024"', `viewBox="${box}" width="1024" height="1024"`);
  if (placed === svg) throw Error("resources/logo.svg has an unexpected view box");
  return placed;
}

function run(program, args, options = {}) {
  const result = spawnSync(program, args, { cwd: root, encoding: "utf8", ...options });
  if (result.error) throw result.error;
  if (result.status !== 0) throw Error(`${program} ${args[0]} (${result.status}): ${result.stderr ?? ""}`);
  return result.stdout?.trim();
}

function writeIcon(output) {
  const temp = mkdtempSync(join(tmpdir(), "argus-icon-"));
  try {
    const iconset = join(temp, "icon.iconset");
    mkdirSync(iconset);
    const source = join(temp, "icon.svg");
    writeFileSync(source, iconCanvas(readFileSync(join(root, "resources/logo.svg"), "utf8")));
    for (const points of [16, 32, 128, 256, 512]) {
      for (const scale of [1, 2]) {
        const size = points * scale;
        // macOS puts an icon whose outline it does not recognize on a grey
        // tile, and recognizes none this small. Without them it scales the
        // next larger one down.
        if (size < 64) continue;
        const name = `icon_${points}x${points}${scale === 2 ? "@2x" : ""}.png`;
        run("sips", ["-s", "format", "png", "--resampleHeightWidth", String(size), String(size), source, "--out", join(iconset, name)]);
      }
    }
    run("iconutil", ["--convert", "icns", "--output", output, iconset]);
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
}

/**
 * Compiler flags that leave the paths of this machine, and with them the
 * user's name, out of the program: panic messages name source files.
 */
export function pathFlags(home, cargoHome, sources) {
  // The last that fits is taken.
  return [
    [home, "~"],
    [cargoHome, "/cargo"],
    [sources, "/argus"],
  ].map(([from, to]) => `--remap-path-prefix=${from}=${to}`);
}

export function bundle(argv = process.argv.slice(2)) {
  if (process.platform !== "darwin") throw Error("Argus.app is packaged on macOS.");
  let identity = "-";
  let build = true;
  for (let i = 0; i < argv.length; i++) {
    if (argv[i] === "--skip-build") build = false;
    else if (argv[i] === "--identity" && argv[i + 1]) identity = argv[++i];
    else throw Error(`Unknown argument: ${argv[i]}`);
  }
  const metadata = JSON.parse(readFileSync(join(root, "resources/app.json"), "utf8"));
  const cross = process.arch !== "arm64";
  if (build) {
    run("cargo", ["build", "--locked", "--release", ...(cross ? ["--target", TARGET] : []), "-p", "argus", "--bin", "argus"], {
      stdio: "inherit",
      env: {
        ...process.env,
        MACOSX_DEPLOYMENT_TARGET: MINIMUM_SYSTEM,
        // Separated so that a path may have spaces.
        CARGO_ENCODED_RUSTFLAGS: pathFlags(homedir(), process.env.CARGO_HOME ?? join(homedir(), ".cargo"), root).join("\x1f"),
      },
    });
  }
  const release = cross ? join(root, "target", TARGET, "release") : join(root, "target/release");
  const app = join(release, "bundle", `${metadata.productName}.app`);
  const contents = join(app, "Contents");
  rmSync(app, { recursive: true, force: true });
  mkdirSync(join(contents, "MacOS"), { recursive: true });
  mkdirSync(join(contents, "Resources"));
  copyFileSync(join(release, "argus"), join(contents, "MacOS/argus"));
  for (const name of ["LICENSE", "THIRD-PARTY-NOTICES-macOS.txt"])
    copyFileSync(join(root, name), join(contents, "Resources", name));
  writeIcon(join(contents, "Resources/icon.icns"));
  const languages = bundleLanguages(
    readdirSync(join(root, "locales"), { withFileTypes: true }).filter((e) => e.isDirectory()).map((e) => e.name),
  );
  writeFileSync(
    join(contents, "Info.plist"),
    infoPlist(metadata, { build: run("git", ["rev-list", "--count", "HEAD"]), languages }),
  );
  run("plutil", ["-lint", join(contents, "Info.plist")]);
  // The hardened runtime and a timestamp are what notarization asks for; an
  // ad hoc signature has no use for either.
  const signing = identity === "-" ? [] : ["--options", "runtime", "--timestamp"];
  run("codesign", ["--force", "--sign", identity, ...signing, app]);
  run("codesign", ["--verify", "--strict", app]);
  const megabytes = (statSync(join(contents, "MacOS/argus")).size / 1e6).toFixed(1);
  console.log(t(`已生成 ${app}（主程序 ${megabytes} MB）`, `Wrote ${app} (executable ${megabytes} MB)`));
  return app;
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) {
  try {
    bundle();
  } catch (error) {
    console.error(`${t("[错误]", "[error]")} ${error.message}`);
    process.exit(1);
  }
}
