import type { SwapClientInterface } from "kaleidoswap-react-native";

export interface Route {
  kind: "submarine" | "reverse" | "chain";
  from: string;
  to: string;
  /** Base units of the asset you send: sats for BTC and L-BTC, not L-USDT. */
  minimal: bigint;
  maximal: bigint;
  percentage: number;
  minerFee: bigint;
  hash: string;
}

type Card<Fees> = {
  hash: string;
  limits: { minimal: bigint; maximal: bigint };
  fees: { percentage: number; minerFees: Fees };
};

function rows<Fees>(
  kind: Route["kind"],
  pairs: Map<string, Map<string, Card<Fees>>>,
  minerFee: (fees: Fees) => bigint,
): Route[] {
  return [...pairs].flatMap(([from, tos]) =>
    [...tos].map(([to, card]) => ({
      kind,
      from,
      to,
      minimal: card.limits.minimal,
      maximal: card.limits.maximal,
      percentage: card.fees.percentage,
      minerFee: minerFee(card.fees.minerFees),
      hash: card.hash,
    })),
  );
}

/**
 * What the maker will trade right now, and on what terms. No keys and no
 * funds. ARKD is quoted over the Intents corridor, not here: see corridor.ts.
 */
export async function pairs(api: SwapClientInterface): Promise<Route[]> {
  const [submarine, reverse, chain] = await Promise.all([
    api.getSubmarinePairs(),
    api.getReversePairs(),
    api.getChainPairs(),
  ]);
  return [
    ...rows("submarine", submarine.pairs, (fees) => fees),
    ...rows("reverse", reverse.pairs, (fees) => fees.lockup + fees.claim),
    ...rows(
      "chain",
      chain.pairs,
      (fees) => fees.server + fees.user.lockup + fees.user.claim,
    ),
  ];
}
