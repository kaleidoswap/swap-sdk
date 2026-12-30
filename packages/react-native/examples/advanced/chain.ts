import {
  ChainClaim,
  CreateChainRequest,
  Fee,
  Side,
  SwapScript,
  SwapTransactionParams,
  TransactionOptions,
  btcChainFromNetwork,
  lbtcChainFromNetwork,
  validateChainTimeoutHeadroom,
} from "kaleidoswap-react-native";

import { checkLimits, waitForAny, type Engine, type SaveSwap } from "./common";

/** Liquid blocks the maker's lock must have left before its timeout when we fund. */
const MIN_CLAIM_HEADROOM_BLOCKS = 120;

/**
 * On-chain BTC -> L-BTC on Liquid, step by step. You lock bitcoin, the maker
 * locks L-BTC against the same preimage, and we claim it; if the maker never
 * does, the bitcoin is refunded. The SDK owns no wallet, so `onFunding` gets
 * what to fund.
 *
 * The two legs have independent keys, so one swap takes two swap indexes:
 * `swapIndex` claims and `swapIndex + 1n` refunds. Never reuse either.
 */
export async function chain(
  { network, api, chain: chains, master }: Engine,
  swapIndex: bigint,
  sats: bigint,
  liquidClaimAddress: string,
  refundAddress: string,
  save: SaveSwap,
  onFunding: (address: string, sats: bigint) => void,
  onStatus: (status: string) => void,
): Promise<{ kind: "claimed" | "refunded"; txid: string }> {
  const bitcoin = btcChainFromNetwork(network);
  const liquid = lbtcChainFromNetwork(network);
  const claimKey = master.deriveSwapKey(swapIndex);
  const refundKey = master.deriveSwapKey(swapIndex + 1n);
  const preimage = master.derivePreimage(swapIndex);

  // Passing the card's hash back is what holds the maker to these terms.
  const card = (await api.getChainPairs()).pairs.get("BTC")?.get("L-BTC");
  if (!card) throw new Error("the maker does not advertise BTC -> L-BTC");
  checkLimits(sats, card.limits);

  // Returns only a response whose lockup we can refund and whose other leg we
  // can claim, for the amounts the card gives.
  const response = await api.createChainSwap(
    CreateChainRequest.create({
      from: bitcoin,
      to: liquid,
      preimageHash: preimage.sha256(),
      claimPublicKey: claimKey.public_(),
      refundPublicKey: refundKey.public_(),
      userLockAmount: sats,
      pairHash: card.hash,
    }),
  );
  // Our own chain tips, never the maker's: the L-BTC leg must leave time to
  // claim, and our refund must open only after it.
  validateChainTimeoutHeadroom(
    response,
    bitcoin,
    await chains.bitcoinTipHeight(),
    liquid,
    await chains.liquidTipHeight(),
    MIN_CLAIM_HEADROOM_BLOCKS,
  );
  const lockupScript = SwapScript.fromChain(
    bitcoin,
    Side.Lockup,
    response.lockupDetails,
    refundKey.public_(),
  );
  const claimScript = SwapScript.fromChain(
    liquid,
    Side.Claim,
    response.claimDetails,
    claimKey.public_(),
  );
  await save(swapIndex, response);
  onFunding(
    response.lockupDetails.lockupAddress,
    response.lockupDetails.amount,
  );

  const common = { swapId: response.id, chainClient: chains, boltzApi: api };
  const { swapAuth } = response;
  const outcome = await waitForAny(
    api,
    response.id,
    [
      "transaction.server.confirmed",
      "transaction.lockupFailed",
      "transaction.failed",
      "transaction.refunded",
      "swap.expired",
    ],
    onStatus,
  );
  if (outcome !== "transaction.server.confirmed") {
    // Cooperative first; the script path opens at the lockup's timeout.
    const params = (cooperative: boolean) =>
      SwapTransactionParams.create({
        ...common,
        outputAddress: refundAddress,
        fee: new Fee.Relative(2),
        keys: refundKey,
        options: TransactionOptions.create({ cooperative, swapAuth }),
      });
    const refund = await lockupScript
      .constructRefund(params(true))
      .catch(() => lockupScript.constructRefund(params(false)));
    return { kind: "refunded", txid: await chains.broadcastTx(refund) };
  }

  // The claim reveals the preimage, so `constructClaim` checks the maker's
  // lockup on our own chain client first. A cooperative claim also signs the
  // maker's claim of our lockup, which is why it takes the refund key.
  const params = (options: TransactionOptions) =>
    SwapTransactionParams.create({
      ...common,
      outputAddress: liquidClaimAddress,
      fee: new Fee.Relative(0.1),
      keys: claimKey,
      options,
    });
  const cooperative = TransactionOptions.create({
    cooperative: true,
    swapAuth,
    chainClaim: ChainClaim.create({ keys: refundKey, lockupScript }),
  });
  const byScript = TransactionOptions.create({ cooperative: false, swapAuth });
  const claim = await claimScript
    .constructClaim(preimage, params(cooperative))
    .catch(() => claimScript.constructClaim(preimage, params(byScript)));
  const txid = await chains.broadcastTx(claim);
  await waitForAny(api, response.id, ["transaction.claimed"], onStatus);
  return { kind: "claimed", txid };
}
