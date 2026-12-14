import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import { test } from "node:test";
import { bundleLanguages, iconCanvas, infoPlist, pathFlags } from "../bundle-macos.mjs";

const metadata = {
  productName: "Argus",
  version: "1.2.3-beta.1",
  identifier: "dev.argus.test",
  copyright: "© Test & <contributors>",
};

test("the property list names the build and escapes its text", () => {
  const text = infoPlist(metadata, { build: 672, languages: ["en", "zh-Hans"] });
  assert.ok(text.includes("<key>CFBundleIdentifier</key><string>dev.argus.test</string>"));
  assert.ok(text.includes("<key>CFBundleShortVersionString</key><string>1.2.3</string>"));
  assert.ok(text.includes("<key>CFBundleVersion</key><string>672</string>"));
  assert.ok(text.includes("<array><string>en</string><string>zh-Hans</string></array>"));
  assert.ok(text.includes("<key>CFBundleAllowMixedLocalizations</key><true/>"));
  assert.ok(text.includes("© Test &amp; &lt;contributors&gt;"));
});

test("every interface language has its macOS name, English first", () => {
  const tags = readdirSync(new URL("../../locales", import.meta.url), { withFileTypes: true })
    .filter((entry) => entry.isDirectory())
    .map((entry) => entry.name);
  const languages = bundleLanguages(tags);
  assert.equal(languages[0], "en");
  assert.equal(languages.length, tags.length);
  for (const name of ["zh-Hans", "zh-Hant", "pt-BR", "ja"]) assert.ok(languages.includes(name), name);
});

test("the icon is drawn on the macOS grid", () => {
  const logo = readFileSync(new URL("../../resources/logo.svg", import.meta.url), "utf8");
  const [x, y, side] = /viewBox="([^"]+)"/.exec(iconCanvas(logo))[1].split(" ").map(Number);
  assert.equal(Math.round((928 * 1024) / side), 824);
  assert.ok(Math.abs(x + side / 2 - 512) < 0.01 && x === y);
  assert.throws(() => iconCanvas("<svg/>"));
});

test("the paths of the machine are named from the widest to the narrowest", () => {
  assert.deepEqual(pathFlags("/Users/me", "/Users/me/.cargo", "/Users/me/a b/argus"), [
    "--remap-path-prefix=/Users/me=~",
    "--remap-path-prefix=/Users/me/.cargo=/cargo",
    "--remap-path-prefix=/Users/me/a b/argus=/argus",
  ]);
});
