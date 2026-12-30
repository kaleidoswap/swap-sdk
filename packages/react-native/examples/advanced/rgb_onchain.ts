import {
  RgbOnchainAmountDirection,
  RgbOnchainSwapState,
  type RgbOnchainOutpoint,
  type RgbOnchainSwapStatus,
  type SwapClientInterface,
} from "kaleidoswap-react-native";

/** The two signing steps, which belong to an rgb-lib wallet. Messages are JSON text. */
export interface RgbOnchainWallet {
  /** rgb-lib's accept_swap_offer: the offer in, the request out. */
  acceptSwapOffer(offerJson: string): Promise<string>;
  /**
   * Every coin the wallet holds: rgb-lib's list_unspents. rgb-lib before
   * kaleidoswap/rgb-lib#18 signs any of them a proposal lists, so the SDK
   * refuses a proposal that lists one as the maker's.
   */
  listUnspents(): Promise<RgbOnchainOutpoint[]>;
  /** rgb-lib's complete_swap_proposal: the proposal in, the completion out. */
  completeSwapProposal(proposalJson: string): Promise<string>;
  /** rgb-lib's accept_swap_transfers, with the finalized completion. */
  acceptSwapTransfers(completionJson: string): Promise<void>;
}

const TERMINAL = [
  RgbOnchainSwapState.Claimed,
  RgbOnchainSwapState.Expired,
  RgbOnchainSwapState.Cancelled,
  RgbOnchainSwapState.Failed,
];

/**
 * On-chain BTC -> USDT-RGB in one transaction: no HTLC and no refund. The SDK
 * quotes, verifies and tracks; the wallet signs. Swap the pair's sides for the
 * other direction. The live signet maker ships these pairs disabled.
 *
 * `minToAmount` is the price protection: the least you accept to receive, in
 * the output asset's base units (sats, or USDT-RGB's 6-decimal units).
 */
export async function rgbOnchain(
  api: SwapClientInterface,
  wallet: RgbOnchainWallet,
  sats: bigint,
  minToAmount: bigint,
  usdtRgbAssetId: string,
  /** rgb-lib's network name for the wallet, such as "Signet". */
  bitcoinNetwork: string,
  onStatus: (swap: RgbOnchainSwapStatus) => void,
): Promise<string> {
  // Throws unless the quote, and the offer in it, are what we asked.
  const quote = await api.rgbOnchainQuote(
    {
      pair: "BTC@L1/USDT-RGB@L1",
      amount: sats,
      direction: RgbOnchainAmountDirection.From,
    },
    {
      assetId: usdtRgbAssetId,
      bitcoinNetwork,
      proxyUrl: undefined,
      maxNetworkFeeSat: 10_000n,
      maxServiceFee: undefined,
      minToAmount,
      maxFromAmount: undefined,
      maxOfferTtlSecs: 3_600n,
      // Sats each RGB output carries; rgb-lib's default is 1,000.
      maxRgbOutputSat: 2_000n,
    },
    BigInt(Math.floor(Date.now() / 1000)),
  );
  const request = await wallet.acceptSwapOffer(quote.offerJson);
  const { proposalJson } = await api.rgbOnchainRequest(
    quote.id,
    request,
    await wallet.listUnspents(),
  );
  const completion = await wallet.completeSwapProposal(proposalJson);
  // The maker signs last and broadcasts.
  const { txid, completionJson } = await api.rgbOnchainComplete(
    quote.id,
    completion,
  );

  for (;;) {
    const swap = await api.rgbOnchainSwap(quote.id);
    onStatus(swap);
    if (swap.status === RgbOnchainSwapState.Claimed) break;
    if (TERMINAL.includes(swap.status))
      throw new Error(`swap ${quote.id} ended ${swap.state}, not settled`);
    await new Promise((resolve) => setTimeout(resolve, 5000));
  }
  await wallet.acceptSwapTransfers(completionJson);
  return txid;
}
