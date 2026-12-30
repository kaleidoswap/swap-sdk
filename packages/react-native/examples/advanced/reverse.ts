import {
  CreateReverseRequest,
  Fee,
  SwapScript,
  SwapTransactionParams,
  TransactionOptions,
  btcChainFromNetwork,
  validateReverseTimeoutHeadroom,
} from "kaleidoswap-react-native";

import { checkLimits, waitForAny, type Engine, type SaveSwap } from "./common";

/**
 * Blocks the lockup must have left before its timeout when we pay: room to
 * confirm, then the claim path's own safety margin.
 */
const MIN_TIMEOUT_HEADROOM_BLOCKS = 12;

/**
 * A Lightning payment -> on-chain BTC, step by step. The maker locks bitcoin
 * once its hold invoice is paid, and we claim it with the preimage. Returns the
 * claim's txid. `../simple/reverse.ts` is a reverse swap through `KaleidoSwap`.
 *
 * `swapIndex` must be new for every swap: reusing one reuses claim material.
 */
export async function reverse(
  { network, api, chain, master }: Engine,
  swapIndex: bigint,
  sats: bigint,
  claimAddress: string,
  save: SaveSwap,
  onInvoice: (invoice: string) => void,
  onStatus: (status: string) => void,
): Promise<string> {
  const bitcoin = btcChainFromNetwork(network);
  const claimKey = master.deriveSwapKey(swapIndex);
  const preimage = master.derivePreimage(swapIndex);

  // Passing the card's hash back is what holds the maker to these terms.
  const card = (await api.getReversePairs()).pairs.get("BTC")?.get("BTC");
  if (!card) throw new Error("the maker does not advertise BTC -> BTC");
  checkLimits(sats, card.limits);

  // Returns only a response whose invoice carries our amount and payment hash,
  // and whose lockup our key can claim. Never pay without that.
  const response = await api.createReverseSwap(
    CreateReverseRequest.create({
      from: bitcoin,
      to: bitcoin,
      invoiceAmount: sats,
      preimageHash: preimage.sha256(),
      claimPublicKey: claimKey.public_(),
      pairHash: card.hash,
    }),
  );
  // The maker refunds its lockup at the timeout. Check it against our own chain
  // tip, never the maker's: a nearly mature lockup is not one to pay.
  validateReverseTimeoutHeadroom(
    response,
    await chain.bitcoinTipHeight(),
    MIN_TIMEOUT_HEADROOM_BLOCKS,
  );
  const script = SwapScript.fromReverse(bitcoin, response, claimKey.public_());
  await save(swapIndex, response);
  onInvoice(response.invoice!);
  await waitForAny(api, response.id, ["transaction.confirmed"], onStatus);

  // The claim reveals the preimage, so `constructClaim` checks the lockup on
  // our chain client first: confirmed, and clear of the timeout. The maker
  // co-signs a key-path claim; the script path needs nothing from it.
  const params = (cooperative: boolean) =>
    SwapTransactionParams.create({
      outputAddress: claimAddress,
      fee: new Fee.Relative(2),
      swapId: response.id,
      keys: claimKey,
      chainClient: chain,
      boltzApi: api,
      options: TransactionOptions.create({
        cooperative,
        swapAuth: response.swapAuth,
      }),
    });
  const claim = await script
    .constructClaim(preimage, params(true))
    .catch(() => script.constructClaim(preimage, params(false)));
  const txid = await chain.broadcastTx(claim);

  // The maker settles the hold invoice once it sees the preimage on chain.
  await waitForAny(api, response.id, ["invoice.settled"], onStatus);
  return txid;
}
