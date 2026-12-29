/**
 * Chain swap with the engine: on-chain BTC -> L-BTC on Liquid.
 *
 * You lock bitcoin, the maker locks L-BTC against the same preimage, and we
 * claim it; if the maker never does, we refund the bitcoin. The two legs have
 * independent keys, so one swap takes two swap indexes: `KALEIDO_SWAP_INDEX`
 * claims and the next one refunds. The SDK owns no wallet, so it prints what
 * to fund.
 *
 *   KALEIDO_SWAP_MNEMONIC="…12 words…" LIQUID_CLAIM_ADDRESS="tlq1…" \
 *     REFUND_ADDRESS="tb1…" node examples/advanced/chain.ts
 */
import {
  SwapScript,
  esploraTipHeight,
  init,
  validateChainTimeoutHeadroom,
  type TxParams,
} from "kaleidoswap";

import {
  apiClient,
  bitcoinAddress,
  bitcoinEsplora,
  checkLimits,
  die,
  liquidAddress,
  liquidEsplora,
  makerUrl,
  network,
  optionalInt,
  saveSwap,
  swapKeys,
  waitForAny,
  waitForStatus,
} from "./common.ts";

/** Liquid blocks the maker's lock must have left before its timeout when we fund. */
const MIN_CLAIM_HEADROOM_BLOCKS = 120;

try {
  await init();

  const net = network();
  const api = apiClient(net);
  const bitcoinUrl = bitcoinEsplora(net);
  const liquidUrl = liquidEsplora(net);
  const amount = optionalInt("LOCKUP_AMOUNT_SATS", 50_000);
  const claimAddress = liquidAddress("LIQUID_CLAIM_ADDRESS", net);
  const refundAddress = bitcoinAddress("REFUND_ADDRESS", net);
  const { swapIndex, master } = swapKeys(net);
  const claimKey = master.deriveSwapKey(swapIndex);
  const refundKey = master.deriveSwapKey(swapIndex + 1n);
  const preimage = master.derivePreimage(swapIndex);

  // Passing the card's hash back is what holds the maker to these terms.
  const card = (await api.chainPairs())?.BTC?.["L-BTC"];
  if (!card)
    throw new Error("the maker does not advertise the BTC -> L-BTC chain pair");
  checkLimits(amount, card.limits);

  // Returns only a response whose lockup we can refund and whose other leg we
  // can claim, for the amounts the card gives.
  const response = await api.createChainSwap(net, {
    from: "BTC",
    to: "L-BTC",
    preimageHash: preimage.sha256,
    claimPublicKey: claimKey.publicKey,
    refundPublicKey: refundKey.publicKey,
    userLockAmount: amount,
    pairHash: card.hash,
  });
  // Our own chain tips, never the maker's: the L-BTC leg must leave time to
  // claim, and our refund must open only after it.
  const [bitcoinTip, liquidTip] = await Promise.all([
    esploraTipHeight(bitcoinUrl),
    esploraTipHeight(liquidUrl),
  ]);
  validateChainTimeoutHeadroom(
    response,
    net,
    "bitcoin",
    bitcoinTip,
    "liquid",
    liquidTip,
    MIN_CLAIM_HEADROOM_BLOCKS,
  );
  const lockupScript = SwapScript.fromChain(
    "bitcoin",
    net,
    "lockup",
    response.lockupDetails,
    refundKey.publicKey,
  );
  const claimScript = SwapScript.fromChain(
    "liquid",
    net,
    "claim",
    response.claimDetails,
    claimKey.publicKey,
  );
  const saved = await saveSwap(net, swapIndex, response);

  console.log(`swap id:      ${response.id}`);
  console.log(
    `swap indexes: ${swapIndex} and ${swapIndex + 1n}  (never reuse either)`,
  );
  console.log(`saved to:     ${saved}`);
  console.log(
    `\nFund exactly ${response.lockupDetails.amount} sat to:\n` +
      `  ${response.lockupDetails.lockupAddress}\n`,
  );
  console.log("Waiting for the maker to lock the L-BTC.");

  const common = {
    swapId: response.id,
    makerBaseUrl: makerUrl(net),
    network: net,
    bitcoinEsploraUrl: bitcoinUrl,
    liquidEsploraUrl: liquidUrl,
    swapAuth: response.swapAuth ?? undefined,
  };
  const outcome = await waitForAny(api, response.id, [
    "transaction.server.confirmed",
    "transaction.lockupFailed",
    "transaction.failed",
    "transaction.refunded",
    "swap.expired",
  ]);
  if (outcome !== "transaction.server.confirmed") {
    // Cooperative first; the script path opens at the lockup's timeout.
    console.log(`\n${outcome}: refunding the lockup to ${refundAddress}`);
    const params = (cooperative: boolean): TxParams => ({
      ...common,
      outputAddress: refundAddress,
      keysSecretHex: refundKey.secretKey,
      feeSatPerVb: 2,
      cooperative,
    });
    const refund = await lockupScript
      .constructRefund(params(true))
      .catch((error) => {
        console.log(
          `cooperative refund unavailable (${error.message}); refunding by script path`,
        );
        return lockupScript.constructRefund(params(false));
      });
    console.log(
      `\nrefund broadcast: ${await refund.broadcast(net, bitcoinUrl)}`,
    );
  } else {
    // The claim reveals the preimage, so both calls check the maker's lockup on
    // our own Esplora first. A cooperative claim also signs the maker's claim
    // of our lockup, which is why it takes the refund key.
    const params: TxParams = {
      ...common,
      outputAddress: claimAddress,
      keysSecretHex: claimKey.secretKey,
      feeSatPerVb: 0.1,
    };
    const claim = await claimScript
      .constructCooperativeClaim(
        preimage.preimage,
        params,
        lockupScript,
        refundKey.secretKey,
      )
      .catch((error) => {
        console.log(
          `cooperative claim unavailable (${error.message}); claiming by script path`,
        );
        return claimScript.constructClaim(preimage.preimage, {
          ...params,
          cooperative: false,
        });
      });
    console.log(
      `\nclaim broadcast: ${await claim.broadcast(net, undefined, liquidUrl)}`,
    );

    await waitForStatus(api, response.id, "transaction.claimed");
    console.log(
      `\nDone: ${response.claimDetails.amount} sat of L-BTC claimed to ${claimAddress}`,
    );
  }
} catch (error) {
  die(error);
}
