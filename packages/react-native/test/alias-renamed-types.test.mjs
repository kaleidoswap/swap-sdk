import assert from "node:assert/strict";
import { test } from "node:test";

import { RENAMED, aliasRenamedTypes, isAliased } from "../scripts/alias-renamed-types.mjs";

// The two shapes ubrn renders: an enum, and a record's type and factory.
const GENERATED = RENAMED.map((name) =>
  name === "SwapState"
    ? `export enum RgbOnchain${name} {}`
    : `export type RgbOnchain${name} = {};\nexport const RgbOnchain${name} = {};`,
).join("\n");

test("exports every renamed type under its old name", () => {
  const source = aliasRenamedTypes(GENERATED);
  for (const name of RENAMED) {
    assert.match(source, new RegExp(`@deprecated .*\\n  RgbOnchain${name} as Atomic${name},`));
  }
  assert.ok(isAliased(source));
  assert.ok(!isAliased(GENERATED));
});

test("a second run changes nothing", () => {
  const once = aliasRenamedTypes(GENERATED);
  assert.equal(aliasRenamedTypes(once), once);
});

test("refuses a generated file without one of the types", () => {
  assert.throws(
    () => aliasRenamedTypes(GENERATED.replaceAll("RgbOnchainOutpoint", "Other")),
    /no generated RgbOnchainOutpoint to alias/,
  );
});
