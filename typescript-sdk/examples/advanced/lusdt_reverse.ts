/**
 * A Lightning payment -> L-USDT on Liquid.
 *
 * The same steps as reverse.ts, with two differences: `LUSDT_ASSET_ID` pins the
 * asset, and the claim's fee is paid in L-BTC, which the L-USDT lockup does not
 * hold. The SDK writes a PSET template, your Liquid wallet funds it, and the
 * SDK checks the result and signs the swap input. The Rust examples' README
 * describes the two files.
 *
 *   KALEIDO_SWAP_MNEMONIC="…12 words…" LUSDT_ASSET_ID="<asset id>" \
 *     LUSDT_CLAIM_ADDRESS="tlq1…" node examples/advanced/lusdt_reverse.ts
 */
import { readFile, writeFile } from "node:fs/promises";

import {
  SwapScript,
  esploraTipHeight,
  init,
  toJson,
  validateReverseTimeoutHeadroom,
} from "kaleidoswap";

import {
  apiClient,
  checkLimits,
  die,
  fileExists,
  liquidAddress,
  liquidEsplora,
  makerUrl,
  network,
  optionalInt,
  requiredEnv,
  saveSwap,
  swapKeys,
  waitForFile,
  waitForStatus,
} from "./common.ts";

/** Blocks the lockup must have left before its timeout when we pay. */
const MIN_TIMEOUT_HEADROOM_BLOCKS = 120;

try {
  await init();

  const net = network();
  const api = apiClient(net);
  const esplora = liquidEsplora(net);
  const amount = optionalInt("INVOICE_AMOUNT_SATS", 50_000);
  const claimAddress = liquidAddress("LUSDT_CLAIM_ADDRESS", net);
  const templatePath =
    process.env.LUSDT_PSET_TEMPLATE ?? "lusdt-reverse-claim-template.json";
  const fundedPath =
    process.env.LUSDT_FUNDED_PSET ?? "lusdt-reverse-funded-pset.json";
  if (await fileExists(fundedPath))
    throw new Error(
      `${fundedPath} already exists; remove the stale wallet response before starting`,
    );
  const { swapIndex, master } = swapKeys(net);
  const claimKey = master.deriveSwapKey(swapIndex);
  const preimage = master.derivePreimage(swapIndex);

  // Passing the card's hash back is what holds the maker to these terms.
  const card = (await api.reversePairs())?.BTC?.["L-USDT"];
  if (!card)
    throw new Error(
      "the maker does not advertise the BTC -> L-USDT reverse pair",
    );
  checkLimits(amount, card.limits);

  // Returns only a response whose invoice carries our amount and payment hash,
  // and whose lockup holds the pinned asset for our key. The maker does not get
  // to say which asset is L-USDT.
  const response = await api.createReverseSwap(
    net,
    {
      from: "BTC",
      to: "L-USDT",
      invoiceAmount: amount,
      preimageHash: preimage.sha256,
      claimPublicKey: claimKey.publicKey,
      pairHash: card.hash,
    },
    undefined,
    requiredEnv("LUSDT_ASSET_ID"),
  );
  // Our own chain tip, never the maker's: a nearly mature lockup is not one to
  // pay.
  validateReverseTimeoutHeadroom(
    response,
    await esploraTipHeight(esplora),
    MIN_TIMEOUT_HEADROOM_BLOCKS,
  );
  const script = SwapScript.fromReverse(
    "liquid",
    net,
    response,
    claimKey.publicKey,
  );
  const saved = await saveSwap(net, swapIndex, response);

  console.log(`swap id:    ${response.id}`);
  console.log(`swap index: ${swapIndex}  (never reuse it)`);
  console.log(`saved to:   ${saved}`);
  console.log(`payout:     ${response.onchainAmount} L-USDT units`);
  console.log(`\nPay this invoice (${amount} sat):\n\n${response.invoice}\n`);
  console.log("Waiting for the maker's Liquid lockup to confirm.");
  await waitForStatus(api, response.id, "transaction.confirmed");

  const quotedFeeCap = BigInt(card.fees.minerFees.claim);
  const prepared = await script.prepareLiquidClaim({
    outputAddress: claimAddress,
    maxFee: optionalInt("MAX_CLAIM_FEE_SATS", Number(quotedFeeCap)),
    quotedFeeCap,
    swapId: response.id,
    makerBaseUrl: makerUrl(net),
    network: net,
    liquidEsploraUrl: esplora,
  });
  await writeFile(templatePath, toJson(prepared.template(), 2));
  console.log(
    `wallet request written to ${templatePath}; waiting for ${fundedPath}`,
  );

  // The wallet adds an L-BTC fee input, optional L-BTC change, and an explicit
  // fee output; blinds outputs when needed; signs only its inputs; and returns
  // the funded PSET plus the payout output's unblinded secrets.
  await waitForFile(fundedPath);
  const { pset, paymentOutputSecrets } = JSON.parse(
    await readFile(fundedPath, "utf8"),
  );
  const claim = await prepared.finalizeClaim(
    {
      pset,
      paymentOutputSecrets: {
        ...paymentOutputSecrets,
        value: BigInt(paymentOutputSecrets.value),
      },
    },
    claimKey.secretKey,
    preimage.preimage,
  );
  console.log(
    `\nclaim broadcast: ${await claim.broadcast(net, undefined, esplora)}`,
  );

  await waitForStatus(api, response.id, "invoice.settled");
  console.log("\nDone: the L-USDT was claimed to your wallet.");
} catch (error) {
  die(error);
}
