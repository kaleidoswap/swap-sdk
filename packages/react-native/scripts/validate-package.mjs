#!/usr/bin/env node
import { readFileSync } from "node:fs";
import { access, readFile } from "node:fs/promises";
import { resolve } from "node:path";

import { isAliased } from "./alias-renamed-types.mjs";
import { assertGlueLoadsCrate } from "./check-generated-module.mjs";
import { isGuarded } from "./guard-kaleido-maker.mjs";
import { ARCHIVES, sha256, validateManifest } from "./native-artifacts.mjs";

const required = [
  "src/index.tsx",
  "src/generated/kaleidoswap.ts",
  "react-native.config.js",
  "KaleidoswapSwapSdk.podspec",
  "android/CMakeLists.txt",
  "cpp/kaleidoswap-swap-sdk.cpp",
  "cpp/generated/kaleidoswap.cpp",
];
const missing = [];
for (const path of required) {
  try {
    await access(resolve(path));
  } catch {
    missing.push(path);
  }
}
if (missing.length > 0) {
  throw new Error(
    `refusing to pack an incomplete native module; run npm run ubrn:build first (missing: ${missing.join(", ")})`,
  );
}

// Every file can be present and the module still load nothing: ubrn renders
// the entry and native glue for zero components when it finds none in the
// library, as it did for 0.11.0.
try {
  assertGlueLoadsCrate((path) => readFileSync(path, "utf8"));
} catch (error) {
  throw new Error(`refusing to pack: ${error.message}`);
}

// `ubrn:fixup` adds the in-app refusal to `kaleidoMaker`. A module generated
// without it (by running `ubrn` directly, say) would ship the secret-key
// constructor unguarded.
const generated = await readFile("src/generated/kaleidoswap.ts", "utf8");
if (!isGuarded(generated)) {
  throw new Error(
    "refusing to pack a module whose kaleidoMaker is unguarded; run npm run ubrn:fixup",
  );
}
if (!isAliased(generated)) {
  throw new Error(
    "refusing to pack a module without the deprecated type names; run npm run ubrn:fixup",
  );
}

const packageJson = JSON.parse(await readFile("package.json", "utf8"));
const manifest = JSON.parse(await readFile("native-artifacts.json", "utf8"));
validateManifest(manifest, packageJson.version);

for (const archive of ARCHIVES) {
  let actual;
  try {
    actual = await sha256(archive);
  } catch {
    throw new Error(
      `refusing to pack without ${archive}; compress the native build and run npm run native:manifest`,
    );
  }
  const expected = manifest.artifacts[archive].sha256;
  if (actual !== expected) {
    throw new Error(
      `refusing to pack because ${archive} does not match native-artifacts.json`,
    );
  }
}
