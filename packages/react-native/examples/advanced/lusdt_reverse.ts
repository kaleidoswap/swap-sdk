import {
  CreateReverseRequest,
  Currency,
  LiquidPsetParams,
  SwapScript,
  btcChainFromNetwork,
  lbtcChainFromNetwork,
  validateReverseTimeoutHeadroom,
  type FundedLiquidPset,
  type LiquidPsetTemplate,
} from "kaleidoswap-react-native";

import { checkLimits, waitForAny, type Engine, type SaveSwap } from "./common";

/** Blocks the lockup must have left before its timeout when we pay. */
const MIN_TIMEOUT_HEADROOM_BLOCKS = 120;

/**
 * A Lightning payment -> L-USDT on Liquid. The same steps as reverse.ts, with
 * two differences: `lusdtAssetId` pins the asset, and the claim's fee is paid
 * in L-BTC, which the L-USDT lockup does not hold.
 *
 * `fundPset` is your Liquid wallet: it adds an L-BTC fee input, optional L-BTC
 * change and an explicit fee output, blinds outputs when needed, signs only its
 * own inputs, and returns the payout output's unblinded secrets. The SDK checks
 * the result and signs the swap input. Returns the claim's txid.
 */
export async function lusdtReverse(
  { network, api, chain, master }: Engine,
  swapIndex: bigint,
  sats: bigint,
  claimAddress: string,
  lusdtAssetId: string,
  fundPset: (template: LiquidPsetTemplate) => Promise<FundedLiquidPset>,
  save: SaveSwap,
  onInvoice: (invoice: string) => void,
  onStatus: (status: string) => void,
): Promise<string> {
  const liquid = lbtcChainFromNetwork(network);
  const claimKey = master.deriveSwapKey(swapIndex);
  const preimage = master.derivePreimage(swapIndex);

  // Passing the card's hash back is what holds the maker to these terms.
  const card = (await api.getReversePairs()).pairs.get("BTC")?.get("L-USDT");
  if (!card) throw new Error("the maker does not advertise BTC -> L-USDT");
  checkLimits(sats, card.limits);

  // Returns only a response whose invoice carries our amount and payment hash,
  // and whose lockup holds the pinned asset for our key. The maker does not get
  // to say which asset is L-USDT.
  const response = await api.createReverseSwap(
    CreateReverseRequest.create({
      from: btcChainFromNetwork(network),
      to: liquid,
      fromCurrency: Currency.Btc,
      toCurrency: Currency.LUsdt,
      invoiceAmount: sats,
      preimageHash: preimage.sha256(),
      claimPublicKey: claimKey.public_(),
      pairHash: card.hash,
      lusdtAssetId,
    }),
  );
  // Our own chain tip, never the maker's: a nearly mature lockup is not one to
  // pay.
  validateReverseTimeoutHeadroom(
    response,
    await chain.liquidTipHeight(),
    MIN_TIMEOUT_HEADROOM_BLOCKS,
  );
  const script = SwapScript.fromReverse(liquid, response, claimKey.public_());
  await save(swapIndex, response);
  onInvoice(response.invoice!);
  await waitForAny(api, response.id, ["transaction.confirmed"], onStatus);

  const quotedFeeCap = card.fees.minerFees.claim;
  const prepared = await script.prepareLiquidClaim(
    LiquidPsetParams.create({
      outputAddress: claimAddress,
      maxFee: quotedFeeCap,
      quotedFeeCap,
      swapId: response.id,
      chainClient: chain,
      boltzApi: api,
    }),
  );
  const funded = await fundPset(prepared.template());
  const claim = prepared.finalizeClaim(funded, claimKey, preimage);
  const txid = await chain.broadcastTx(claim);
  await waitForAny(api, response.id, ["invoice.settled"], onStatus);
  return txid;
}
