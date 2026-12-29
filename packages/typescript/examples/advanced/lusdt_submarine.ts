/**
 * L-USDT on Liquid -> a BTC Lightning invoice.
 *
 * The same steps as submarine.ts, with the asset pinned: `LUSDT_ASSET_ID` says
 * which asset is L-USDT, and the maker's pair card is only cross-checked
 * against it.
 *
 *   KALEIDO_SWAP_MNEMONIC="…12 words…" LUSDT_ASSET_ID="<asset id>" \
 *     BOLT11_INVOICE="lntbs…" node examples/advanced/lusdt_submarine.ts
 */
import { init } from "kaleidoswap";

import {
  apiClient,
  die,
  network,
  requiredEnv,
  saveSwap,
  swapKeys,
  waitForStatus,
} from "./common.ts";

try {
  await init();

  const net = network();
  const api = apiClient(net);
  const invoice = requiredEnv("BOLT11_INVOICE");
  const { swapIndex, master } = swapKeys(net);
  const refundKey = master.deriveSwapKey(swapIndex);

  // Passing the card's hash back is what holds the maker to these terms.
  const card = (await api.submarinePairs())?.["L-USDT"]?.BTC;
  if (!card)
    throw new Error(
      "the maker does not advertise the L-USDT -> BTC submarine pair",
    );

  // Returns only a response that matches the invoice, the card, our refund key
  // and the pinned asset. The maker does not get to say which asset is L-USDT.
  const response = await api.createSubmarineSwap(
    net,
    {
      from: "L-USDT",
      to: "BTC",
      invoice,
      refundPublicKey: refundKey.publicKey,
      pairHash: card.hash,
    },
    undefined,
    undefined,
    requiredEnv("LUSDT_ASSET_ID"),
  );
  const saved = await saveSwap(net, swapIndex, response);

  console.log(`swap id:         ${response.id}`);
  console.log(`swap index:      ${swapIndex}  (never reuse it)`);
  console.log(`saved to:        ${saved}`);
  console.log(`L-USDT asset:    ${response.assetId}`);
  console.log(`L-BTC fee asset: ${response.feeAssetId}`);
  console.log(
    `\nFund exactly ${response.expectedAmount} units of that L-USDT asset to:\n` +
      `  ${response.address}\n`,
  );
  console.log(
    "Your Liquid wallet pays the funding transaction's fee in L-BTC.",
  );

  // If the maker cannot pay, the same key refunds the lockup after its timeout
  // through `SwapScript.prepareLiquidRefund`.
  await waitForStatus(api, response.id, "transaction.claimed");
  console.log("\nDone: the invoice was paid and the lockup claimed.");
} catch (error) {
  die(error);
}
