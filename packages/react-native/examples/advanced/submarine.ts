import {
  CreateSubmarineRequest,
  Fee,
  SwapScript,
  SwapTransactionParams,
  TransactionOptions,
  btcChainFromNetwork,
} from "kaleidoswap-react-native";

import { waitForAny, type Engine, type SaveSwap } from "./common";

/**
 * On-chain BTC -> a Lightning invoice, step by step. You lock bitcoin, the
 * maker pays the invoice and claims the lockup; if it cannot pay, the lockup is
 * refunded and the refund's txid returned. The SDK owns no wallet, so
 * `onFunding` gets what to fund. `../simple/submarine.ts` is the same swap
 * through `KaleidoSwap`.
 *
 * `swapIndex` must be new for every swap: reusing one reuses refund material.
 */
export async function submarine(
  { network, api, chain, master }: Engine,
  swapIndex: bigint,
  bolt11Invoice: string,
  refundAddress: string,
  save: SaveSwap,
  onFunding: (address: string, sats: bigint) => void,
  onStatus: (status: string) => void,
): Promise<string | undefined> {
  const bitcoin = btcChainFromNetwork(network);
  const refundKey = master.deriveSwapKey(swapIndex);

  // Passing the card's hash back is what holds the maker to these terms.
  const card = (await api.getSubmarinePairs()).pairs.get("BTC")?.get("BTC");
  if (!card) throw new Error("the maker does not advertise BTC -> BTC");

  // Returns only a response that matches the invoice, the card and our own
  // refund key: a lockup we could not refund fails here, before funding.
  const response = await api.createSwap(
    CreateSubmarineRequest.create({
      from: bitcoin,
      to: bitcoin,
      invoice: bolt11Invoice,
      refundPublicKey: refundKey.public_(),
      pairHash: card.hash,
    }),
  );
  const script = SwapScript.fromSubmarine(
    bitcoin,
    response,
    refundKey.public_(),
  );
  await save(swapIndex, response);
  onFunding(response.address, response.expectedAmount);

  const outcome = await waitForAny(
    api,
    response.id,
    [
      "transaction.claimed",
      "invoice.failedToPay",
      "transaction.lockupFailed",
      "swap.expired",
    ],
    onStatus,
  );
  if (outcome === "transaction.claimed") return undefined;

  // The maker could not pay: take the lockup back. Cooperative first, the maker
  // co-signing so there is no timelock to wait out. The script path needs
  // nothing from it, but opens only at the lockup's timeout.
  const params = (cooperative: boolean) =>
    SwapTransactionParams.create({
      outputAddress: refundAddress,
      fee: new Fee.Relative(2),
      swapId: response.id,
      keys: refundKey,
      chainClient: chain,
      boltzApi: api,
      options: TransactionOptions.create({
        cooperative,
        swapAuth: response.swapAuth,
      }),
    });
  const refund = await script
    .constructRefund(params(true))
    .catch(() => script.constructRefund(params(false)));
  return chain.broadcastTx(refund);
}
