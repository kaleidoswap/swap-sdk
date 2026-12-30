/**
 * Submarine swap with the engine: on-chain BTC -> a Lightning invoice.
 *
 * You lock bitcoin, the maker pays the invoice and claims the lockup. Every
 * step is the caller's: pin the pair card, create, persist, fund, and refund
 * if the maker cannot pay. The SDK owns no wallet, so it prints what to fund.
 * ../simple/submarine.ts is the same swap through `createKaleidoSwap`.
 *
 *   KALEIDO_SWAP_MNEMONIC="…12 words…" BOLT11_INVOICE="lntbs…" \
 *     REFUND_ADDRESS="tb1…" node examples/advanced/submarine.ts
 */
import { SwapScript, init, type TxParams } from "kaleidoswap";

import {
  apiClient,
  bitcoinAddress,
  bitcoinEsplora,
  die,
  makerUrl,
  network,
  requiredEnv,
  saveSwap,
  swapKeys,
  waitForAny,
} from "./common.ts";

try {
  await init();

  const net = network();
  const api = apiClient(net);
  const esplora = bitcoinEsplora(net);
  const invoice = requiredEnv("BOLT11_INVOICE");
  const refundAddress = bitcoinAddress("REFUND_ADDRESS", net);
  const { swapIndex, master } = swapKeys(net);
  const refundKey = master.deriveSwapKey(swapIndex);

  // Passing the card's hash back is what holds the maker to these terms.
  const card = (await api.submarinePairs())?.BTC?.BTC;
  if (!card)
    throw new Error(
      "the maker does not advertise the BTC -> BTC submarine pair",
    );

  // Returns only a response that matches the invoice, the card and our own
  // refund key: a lockup we could not refund fails here, before funding.
  const response = await api.createSubmarineSwap(net, {
    from: "BTC",
    to: "BTC",
    invoice,
    refundPublicKey: refundKey.publicKey,
    pairHash: card.hash,
  });
  const script = SwapScript.fromSubmarine(
    "bitcoin",
    net,
    response,
    refundKey.publicKey,
  );
  const saved = await saveSwap(net, swapIndex, response);

  console.log(`swap id:    ${response.id}`);
  console.log(`swap index: ${swapIndex}  (never reuse it)`);
  console.log(`saved to:   ${saved}`);
  console.log(
    `\nFund exactly ${response.expectedAmount} sat to:\n  ${response.address}\n`,
  );
  if (!response.acceptZeroConf)
    console.log(
      "The maker waits for a confirmation before paying the invoice.",
    );

  const outcome = await waitForAny(api, response.id, [
    "transaction.claimed",
    "invoice.failedToPay",
    "transaction.lockupFailed",
    "swap.expired",
  ]);
  if (outcome === "transaction.claimed") {
    console.log("\nDone: the invoice was paid and the lockup claimed.");
  } else {
    // The maker could not pay: take the lockup back. Cooperative first, the
    // maker co-signing so there is no timelock to wait out.
    console.log(`\n${outcome}: refunding the lockup to ${refundAddress}`);
    const params = (cooperative: boolean): TxParams => ({
      outputAddress: refundAddress,
      swapId: response.id,
      keysSecretHex: refundKey.secretKey,
      makerBaseUrl: makerUrl(net),
      network: net,
      bitcoinEsploraUrl: esplora,
      feeSatPerVb: 2,
      cooperative,
      swapAuth: response.swapAuth ?? undefined,
    });
    const refund = await script.constructRefund(params(true)).catch((error) => {
      // The script path needs nothing from the maker, but opens only at the
      // lockup's timeout. Until then the broadcast is refused.
      console.log(
        `cooperative refund unavailable (${error.message}); refunding by script path`,
      );
      return script.constructRefund(params(false));
    });
    console.log(`\nrefund broadcast: ${await refund.broadcast(net, esplora)}`);
  }
} catch (error) {
  die(error);
}
