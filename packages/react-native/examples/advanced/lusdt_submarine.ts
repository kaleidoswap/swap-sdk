import {
  CreateSubmarineRequest,
  Currency,
  btcChainFromNetwork,
  lbtcChainFromNetwork,
} from "kaleidoswap-react-native";

import { waitForAny, type Engine, type SaveSwap } from "./common";

/**
 * L-USDT on Liquid -> a BTC Lightning invoice. The same steps as submarine.ts,
 * with the asset pinned: `lusdtAssetId` says which asset is L-USDT, and the
 * maker's pair card is only cross-checked against it.
 *
 * `onFunding` gets the exact L-USDT units to send; your Liquid wallet pays that
 * transaction's fee in L-BTC. If the maker cannot pay, the same key refunds the
 * lockup after its timeout through `SwapScript.prepareLiquidRefund`.
 */
export async function lusdtSubmarine(
  { network, api, master }: Engine,
  swapIndex: bigint,
  bolt11Invoice: string,
  lusdtAssetId: string,
  save: SaveSwap,
  onFunding: (address: string, units: bigint) => void,
  onStatus: (status: string) => void,
): Promise<void> {
  const refundKey = master.deriveSwapKey(swapIndex);

  // Passing the card's hash back is what holds the maker to these terms.
  const card = (await api.getSubmarinePairs()).pairs.get("L-USDT")?.get("BTC");
  if (!card) throw new Error("the maker does not advertise L-USDT -> BTC");

  // Returns only a response that matches the invoice, the card, our refund key
  // and the pinned asset. The maker does not get to say which asset is L-USDT.
  const response = await api.createSwap(
    CreateSubmarineRequest.create({
      from: lbtcChainFromNetwork(network),
      to: btcChainFromNetwork(network),
      fromCurrency: Currency.LUsdt,
      toCurrency: Currency.Btc,
      invoice: bolt11Invoice,
      refundPublicKey: refundKey.public_(),
      pairHash: card.hash,
      lusdtAssetId,
    }),
  );
  await save(swapIndex, response);
  onFunding(response.address, response.expectedAmount);
  await waitForAny(api, response.id, ["transaction.claimed"], onStatus);
}
