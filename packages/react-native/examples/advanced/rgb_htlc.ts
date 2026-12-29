import type {
  ColoredRgbPsbt,
  FinalizedRgbSpend,
  KeyPairInterface,
  PreimageInterface,
  RgbPsbtParams,
  RgbPsbtTemplate,
  SwapScriptInterface,
} from "kaleidoswap-react-native";

/** The wallet implements the rgb-lib calls; the SDK never links rgb-lib. */
export interface RgbWalletAdapter {
  /** Add spendable BTC fee inputs and change to an uncolored PSBT. Sign nothing. */
  fundBitcoinPsbt(template: RgbPsbtTemplate): Promise<string>;
  /**
   * Call rgb-lib's psbt_op_prepare_with_expiry with the template's swapOutpoint
   * and assetId, and output_map { [paymentOutputIndex]: amount }. Return
   * rgb-lib's actual allocations, not the template's, and the operation id.
   */
  colorPsbt(
    template: RgbPsbtTemplate,
  ): Promise<{ coloredPsbt: ColoredRgbPsbt; operationId: string }>;
}

/**
 * Claim or refund a USDT-RGB HTLC swap: prepare, fund if needed, color, sign.
 * Pass a preimage for a reverse claim; omit it for a submarine refund. Before
 * claiming, rgb-lib must accept the maker's lock consignment and see its
 * confirmations. Pass the accepted lock transaction in `params.lockupTx`.
 *
 * Afterwards sign the wallet's fee inputs, preserving the SDK's HTLC witness;
 * persist; then psbt_op_mark_broadcast, broadcast, psbt_op_apply and
 * psbt_op_provide_receive_consignment. A refund waits for the timeout; a claim
 * must confirm before it.
 */
export async function finalizeRgbSpend(
  script: SwapScriptInterface,
  params: RgbPsbtParams,
  wallet: RgbWalletAdapter,
  keys: KeyPairInterface,
  preimage?: PreimageInterface,
): Promise<{ finalized: FinalizedRgbSpend; operationId: string }> {
  let spend = preimage
    ? await script.prepareRgbClaim(params)
    : await script.prepareRgbRefund(params);
  if (spend.template().requiresFunding)
    spend = spend.fund(await wallet.fundBitcoinPsbt(spend.template()));
  const { coloredPsbt, operationId } = await wallet.colorPsbt(spend.template());
  const finalized = preimage
    ? spend.finalizeClaim(coloredPsbt, keys, preimage)
    : spend.finalizeRefund(coloredPsbt, keys);
  return { finalized, operationId };
}
