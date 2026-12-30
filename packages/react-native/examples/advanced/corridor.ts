import {
  AmountSide,
  newRfqId,
  type RfqAnswer,
  type SwapClientInterface,
} from "kaleidoswap-react-native";

const now = () => BigInt(Math.floor(Date.now() / 1000));

/**
 * The Arkade Intents corridor: a Lightning payment -> bitcoin on Arkade.
 *
 * Not a Boltz-shaped route: the maker answers with a binding quote or a
 * refusal, and a refusal is a value, not an error. Nothing here pays the
 * invoice; finishing a swap needs an Ark wallet, which is
 * `kaleidoswap-react-native/arkade`'s job.
 *
 * `paymentHash` is `sha256` of your own preimage, hex: the maker never sees the
 * preimage until you claim.
 */
export async function corridorReceive(
  api: SwapClientInterface,
  sats: bigint,
  paymentHash: string,
  payoutAddress: string,
  payoutPubkey: string,
): Promise<RfqAnswer> {
  const answer = await api.quoteLightningReceive({
    rfqId: newRfqId(),
    // "Receive exactly this on Arkade": the maker inverts it through its rate
    // card and rounds UP by a sat or two, so check >=, never equality.
    amountSide: AmountSide.To,
    amount: sats,
    paymentHash,
    payoutAddress,
    payoutPubkey,
    claimPacket: undefined,
  });
  const { quote } = answer;
  if (quote) {
    // Before the MAKER's invoice reaches a payer, it must also pay OUR hash for
    // exactly `fromAmount` and leave time to claim: the Arkade venue checks
    // both. This is what the quote alone can show.
    if (!quote.profile.invoice)
      throw new Error("a receive quote must name the invoice");
    if (quote.toAmount < sats)
      throw new Error("the maker rounds up, never down");
    if (quote.validUntil <= now()) throw new Error("quote already expired");
  }
  return answer;
}

/** The other direction: bitcoin on Arkade -> a Lightning invoice. */
export async function corridorSend(
  api: SwapClientInterface,
  invoice: string,
  refundAddress: string,
  clientRefundPubkey: string,
): Promise<RfqAnswer> {
  const answer = await api.quoteLightningSend({
    rfqId: newRfqId(),
    invoice,
    refundAddress,
    clientRefundPubkey,
  });
  const { quote } = answer;
  if (quote) {
    // Repeat this immediately before funding: the quote must still be valid and
    // leave 90 minutes before its refund deadline. Then derive the covenant
    // with the Arkade venue and refuse to fund on any address mismatch.
    if (quote.validUntil <= now()) throw new Error("quote already expired");
    if ((quote.refundLocktime ?? 0n) - now() < 90n * 60n)
      throw new Error("not enough refund headroom");
  }
  return answer;
}
