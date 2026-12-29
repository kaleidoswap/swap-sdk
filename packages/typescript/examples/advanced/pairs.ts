/**
 * What the maker will trade right now, and on what terms. No keys, no funds,
 * no configuration: run it first.
 *
 *   node examples/advanced/pairs.ts
 */
import { init } from "kaleidoswap";

import { apiClient, die, network } from "./common.ts";

type Card = {
  hash: string;
  limits: { minimal: bigint; maximal: bigint };
  fees: { percentage: number; minerFees: unknown };
};
/** `from -> to -> card`: the JS boundary hands back the map itself. */
type Catalogue = Record<string, Record<string, Card>>;

/** Every leaf of a card's miner fees, whichever of the three shapes it has. */
function total(fees: unknown): bigint {
  if (typeof fees === "bigint" || typeof fees === "number") return BigInt(fees);
  return Object.values(fees as Record<string, unknown>).reduce<bigint>(
    (sum, fee) => sum + total(fee),
    0n,
  );
}

function show(title: string, catalogue: Catalogue): void {
  console.log(`\n${title}`);
  const rows = Object.entries(catalogue).flatMap(([from, tos]) =>
    Object.entries(tos).map(([to, card]) => ({ from, to, card })),
  );
  if (rows.length === 0) console.log("  (none advertised)");
  for (const { from, to, card } of rows) {
    // Base units of the asset you send: sats for BTC and L-BTC, not L-USDT.
    const unit = from === "BTC" || from === "L-BTC" ? "sat" : `${from} units`;
    console.log(
      `  ${`${from} -> ${to}`.padEnd(16)} ` +
        `${card.limits.minimal}-${card.limits.maximal} ${unit}  ` +
        `fee ${card.fees.percentage}% + ${total(card.fees.minerFees)}  ` +
        `hash ${card.hash.slice(0, 12)}…`,
    );
  }
}

try {
  await init();

  const api = apiClient(network());
  const [submarine, reverse, chain] = (await Promise.all([
    api.submarinePairs(),
    api.reversePairs(),
    api.chainPairs(),
  ])) as Catalogue[];

  show(
    "SUBMARINE  (you send the first leg, the maker pays a Lightning invoice)",
    submarine,
  );
  show(
    "REVERSE    (you pay a Lightning invoice, the maker sends the second leg)",
    reverse,
  );
  show(
    "CHAIN      (you send the first leg on chain, the maker sends the second)",
    chain,
  );
  console.log(
    "\nARKD is quoted over the Intents corridor, not here: see corridor.ts.",
  );
} catch (error) {
  die(error);
}
