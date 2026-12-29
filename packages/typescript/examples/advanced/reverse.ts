/**
 * Reverse swap with the engine: a Lightning payment -> on-chain BTC.
 *
 * The maker locks bitcoin once its hold invoice is paid, and we claim it with
 * the preimage. Every step is the caller's: pin the pair card, create, check
 * the timeout against our own chain tip, persist, then claim on confirmation.
 * The only manual step is paying the printed invoice.
 * ../simple/reverse.ts is a reverse swap through `createKaleidoSwap`.
 *
 *   KALEIDO_SWAP_MNEMONIC="…12 words…" BTC_CLAIM_ADDRESS="tb1…" \
 *     node examples/advanced/reverse.ts
 */
import {
  SwapScript,
  esploraTipHeight,
  init,
  validateReverseTimeoutHeadroom,
  type TxParams,
} from "kaleidoswap";

import {
  apiClient,
  bitcoinAddress,
  bitcoinEsplora,
  checkLimits,
  die,
  makerUrl,
  network,
  optionalInt,
  saveSwap,
  swapKeys,
  waitForStatus,
} from "./common.ts";

/**
 * Blocks the lockup must have left before its timeout when we pay: room to
 * confirm, then the claim path's own safety margin.
 */
const MIN_TIMEOUT_HEADROOM_BLOCKS = 12;

try {
  await init();

  const net = network();
  const api = apiClient(net);
  const esplora = bitcoinEsplora(net);
  const amount = optionalInt("INVOICE_AMOUNT_SATS", 50_000);
  const claimAddress = bitcoinAddress("BTC_CLAIM_ADDRESS", net);
  const { swapIndex, master } = swapKeys(net);
  const claimKey = master.deriveSwapKey(swapIndex);
  const preimage = master.derivePreimage(swapIndex);

  // Passing the card's hash back is what holds the maker to these terms.
  const card = (await api.reversePairs())?.BTC?.BTC;
  if (!card)
    throw new Error("the maker does not advertise the BTC -> BTC reverse pair");
  checkLimits(amount, card.limits);

  // Returns only a response whose invoice carries our amount and payment hash,
  // and whose lockup our key can claim. Never pay without that.
  const response = await api.createReverseSwap(net, {
    from: "BTC",
    to: "BTC",
    invoiceAmount: amount,
    preimageHash: preimage.sha256,
    claimPublicKey: claimKey.publicKey,
    pairHash: card.hash,
  });
  // The maker refunds its lockup at the timeout. Check it against our own chain
  // tip, never the maker's: a nearly mature lockup is not one to pay.
  validateReverseTimeoutHeadroom(
    response,
    await esploraTipHeight(esplora),
    MIN_TIMEOUT_HEADROOM_BLOCKS,
  );
  const script = SwapScript.fromReverse(
    "bitcoin",
    net,
    response,
    claimKey.publicKey,
  );
  const saved = await saveSwap(net, swapIndex, response);

  console.log(`swap id:    ${response.id}`);
  console.log(`swap index: ${swapIndex}  (never reuse it)`);
  console.log(`saved to:   ${saved}`);
  console.log(`\nPay this invoice (${amount} sat):\n\n${response.invoice}\n`);
  console.log("Waiting for the maker's lockup to confirm.");
  await waitForStatus(api, response.id, "transaction.confirmed");

  // The claim reveals the preimage, so `constructClaim` checks the lockup on
  // our Esplora first: confirmed, and clear of the timeout. The maker co-signs
  // a key-path claim; the script path needs nothing from it.
  // `claimReverseSwap` wraps the same two calls for an app that polls.
  const params = (cooperative: boolean): TxParams => ({
    outputAddress: claimAddress,
    swapId: response.id,
    keysSecretHex: claimKey.secretKey,
    makerBaseUrl: makerUrl(net),
    network: net,
    bitcoinEsploraUrl: esplora,
    feeSatPerVb: 2,
    cooperative,
    swapAuth: response.swapAuth ?? undefined,
  });
  const claim = await script
    .constructClaim(preimage.preimage, params(true))
    .catch((error) => {
      console.log(
        `cooperative claim unavailable (${error.message}); claiming by script path`,
      );
      return script.constructClaim(preimage.preimage, params(false));
    });
  console.log(`\nclaim broadcast: ${await claim.broadcast(net, esplora)}`);

  // The maker settles the hold invoice once it sees the preimage on chain.
  await waitForStatus(api, response.id, "invoice.settled");
  console.log(
    `\nDone: ${response.onchainAmount} sat claimed to ${claimAddress}`,
  );
} catch (error) {
  die(error);
}
