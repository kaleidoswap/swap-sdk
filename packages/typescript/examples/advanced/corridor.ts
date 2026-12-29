/**
 * The Arkade Intents corridor in both directions: quote, check, track.
 *
 * `arkade:BTC <-> lightning:BTC` is not a Boltz-shaped route: the maker serves
 * it as an RFQ beside its `/v2` surface and answers with a binding quote or a
 * refusal. Nothing here funds a lockup or pays an invoice; finishing a swap
 * needs an Ark wallet, which is `kaleidoswap/arkade`'s job.
 *
 * The default inputs are undecodable on purpose, so the maker refuses before it
 * reserves anything. Set `ARK_PAYOUT_ADDRESS` and `ARK_PAYOUT_PUBKEY` to your
 * own for a real quote.
 *
 *   node examples/advanced/corridor.ts
 */
import { createHash, randomBytes } from "node:crypto";

import {
  IntentsCorridor,
  RFQ_TERMINAL_STATES,
  init,
  isRfqQuote,
  newRfqId,
  type RfqAnswer,
} from "kaleidoswap";

import { apiClient, die, network, optionalInt } from "./common.ts";

/**
 * secp256k1's generator point, x-only: a valid key nobody holds the secret to.
 * Fine for a quote you will not act on; use your own wallet's key otherwise.
 */
const G_X = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";

const now = () => BigInt(Math.floor(Date.now() / 1000));

function describe(answer: RfqAnswer): void {
  // A refusal is the maker's answer, not an error: it arrives as a value.
  if (!isRfqQuote(answer)) return console.log(`  refused: ${answer.reason}`);
  console.log(
    `  quote ${answer.rfq_id.slice(0, 12)}…  give ${answer.from_amount} sats, ` +
      `receive ${answer.to_amount} sats (fee ${answer.from_amount - answer.to_amount} sats)`,
  );
  console.log(
    `  valid until ${answer.valid_until}, refund deadline ${answer.refund_locktime}, ` +
      `lockup ${answer.profile.lockup_address}`,
  );
}

try {
  await init();

  const corridor = new IntentsCorridor(apiClient(network()));
  const amount = optionalInt("ARK_RECEIVE_SATS", 12_000);
  console.log(`corridor: ${corridor.url}`);

  // ---- receive: pay a hold invoice over Lightning, receive on Arkade --------
  // The preimage is YOURS: the maker never sees it until you claim.
  const paymentHash = createHash("sha256")
    .update(randomBytes(32))
    .digest("hex");
  console.log("\nlightning:BTC->arkade:BTC");
  const receive = await corridor.quoteLightningReceive({
    rfq_id: newRfqId(),
    // "Receive exactly this on Arkade": the maker inverts it through its rate
    // card and rounds UP by a sat or two, so check >=, never equality.
    amount_side: "to",
    amount,
    payment_hash: paymentHash,
    payout_address: process.env.ARK_PAYOUT_ADDRESS ?? "not-an-ark-address",
    payout_pubkey: process.env.ARK_PAYOUT_PUBKEY ?? G_X,
  });
  describe(receive);
  if (isRfqQuote(receive)) {
    // Before the MAKER's invoice reaches a payer, it must pay OUR hash for
    // exactly `from_amount`, and leave time to claim before the maker's refund
    // opens. `kaleidoswap/arkade` runs those checks; here is what the quote
    // alone can show.
    if (!receive.profile.invoice)
      throw new Error("a receive quote must name the invoice");
    if (receive.to_amount < amount)
      throw new Error("the maker rounds up, never down");
    if (receive.valid_until <= now()) throw new Error("quote already expired");
    console.log(
      `  pay ${receive.from_amount} sats via ${receive.profile.invoice.slice(0, 40)}…`,
    );
  }

  // ---- send: fund an Arkade lockup, have a Lightning invoice paid -----------
  console.log("\narkade:BTC->lightning:BTC");
  const send = await corridor.quoteLightningSend({
    rfq_id: newRfqId(),
    invoice: process.env.BOLT11_INVOICE ?? "lnbc1...",
    refund_address: process.env.ARK_REFUND_ADDRESS ?? "not-an-ark-address",
    client_refund_pubkey: G_X,
  });
  describe(send);
  if (isRfqQuote(send)) {
    // Immediately before funding: the quote must still be valid and leave 90
    // minutes before its refund deadline. Then derive the covenant with
    // `kaleidoswap/arkade` and refuse to fund on any address mismatch.
    if (send.valid_until <= now()) throw new Error("quote already expired");
    if ((send.refund_locktime ?? 0n) - now() < 90n * 60n)
      throw new Error("not enough refund headroom");
    console.log(
      `  fund ${send.from_amount} sats at ${send.profile.lockup_address}`,
    );
  }

  // ---- track: poll by rfq_id until a terminal state -------------------------
  for (const answer of [receive, send]) {
    if (!isRfqQuote(answer)) continue;
    const status = await corridor.status(answer.rfq_id);
    console.log(
      `\nstatus ${answer.rfq_id.slice(0, 12)}…: ` +
        (status
          ? `${status.state} (terminal: ${RFQ_TERMINAL_STATES.has(status.state)})`
          : "unknown id"),
    );
  }

  // An id the maker never issued is `null`, not an error.
  if ((await corridor.status("0".repeat(64))) !== null)
    throw new Error("the maker knows an id it never issued");
} catch (error) {
  die(error);
}
