#!/usr/bin/env node
/**
 * Export the on-chain RGB types under the names they had before 0.21.0.
 *
 * UniFFI cannot alias a type, so after each `ubrn` generation this appends
 * `export { RgbOnchainQuote as AtomicQuote, … }` to the generated file. An
 * export specifier covers both the type and, for enums and record factories,
 * the value. The old `SwapClient` methods come from `bindings/src/atomic.rs`;
 * delete that file and this script to remove the old names.
 *
 * A type it cannot find is an error, not a no-op: the package would lose an
 * exported name without a word.
 */
import { readFileSync, writeFileSync } from "node:fs";
import { argv, exit } from "node:process";

/** `RgbOnchain<name>` is also exported as `Atomic<name>`. */
export const RENAMED = [
  "AmountDirection",
  "Completion",
  "Outpoint",
  "Pair",
  "PairFees",
  "PairLimits",
  "Proposal",
  "Quote",
  "QuoteExpectations",
  "QuoteRequest",
  "SwapState",
  "SwapStatus",
];

const MARKER = "// Deprecated names, added by scripts/alias-renamed-types.mjs.";

/** The block this script appends. */
const ALIASES =
  `\n${MARKER}\nexport {\n` +
  RENAMED.map(
    (name) => `  /** @deprecated Renamed to {@link RgbOnchain${name}}. */\n  RgbOnchain${name} as Atomic${name},\n`,
  ).join("") +
  "};\n";

/** Whether `source` already carries the aliases this script adds. */
export function isAliased(source) {
  return source.includes(ALIASES);
}

/** The source with the aliases. Idempotent. Throws when a type is missing. */
export function aliasRenamedTypes(source) {
  if (isAliased(source)) {
    return source;
  }
  if (source.includes(MARKER)) {
    throw new Error("the generated file is partly aliased; regenerate it rather than patch it twice");
  }
  const missing = RENAMED.filter((name) => !new RegExp(`^export (type|enum|const) RgbOnchain${name}\\b`, "m").test(source));
  if (missing.length > 0) {
    throw new Error(`found no generated ${missing.map((name) => `RgbOnchain${name}`).join(", ")} to alias`);
  }
  return source + ALIASES;
}

function main(files) {
  if (files.length === 0) {
    console.error("usage: alias-renamed-types.mjs <file...>");
    return 1;
  }
  for (const file of files) {
    const before = readFileSync(file, "utf8");
    const after = aliasRenamedTypes(before);
    if (before === after) {
      console.log(`the renamed types are already aliased in ${file}`);
      continue;
    }
    writeFileSync(file, after);
    console.log(`aliased ${RENAMED.length} renamed types in ${file}`);
  }
  return 0;
}

// Only run when invoked directly, so the functions can be imported by the test.
if (import.meta.url === `file://${argv[1]}`) {
  try {
    exit(main(argv.slice(2)));
  } catch (error) {
    console.error(error.message);
    exit(1);
  }
}
