"""A Lightning payment -> L-USDT on Liquid.

The same steps as reverse.py, with two differences: `LUSDT_ASSET_ID` pins the
asset, and the claim's fee is paid in L-BTC, which the L-USDT lockup does not
hold. The SDK writes a PSET template, your Liquid wallet funds it, and the SDK
checks the result and signs the swap input. The Rust examples' README describes
the two files.

    KALEIDO_SWAP_MNEMONIC="…12 words…" LUSDT_ASSET_ID="<asset id>" \\
    LUSDT_CLAIM_ADDRESS="tlq1…" python examples/advanced/lusdt_reverse.py
"""

import asyncio
import json
import os

import kaleidoswap as sdk

from common import (
    api_client,
    chain_client,
    check_limits,
    liquid_address,
    network,
    optional_int,
    required_env,
    save_swap,
    swap_keys,
    wait_for_file,
    wait_for_status,
)

# Blocks the lockup must have left before its timeout when we pay.
MIN_TIMEOUT_HEADROOM_BLOCKS = 120


async def main():
    net = network()
    liquid = sdk.lbtc_chain_from_network(net)
    api = api_client(net)
    chain = chain_client(net)
    amount = optional_int("INVOICE_AMOUNT_SATS", 50_000)
    claim_address = liquid_address("LUSDT_CLAIM_ADDRESS", net)
    template_path = os.environ.get(
        "LUSDT_PSET_TEMPLATE", "lusdt-reverse-claim-template.json"
    )
    funded_path = os.environ.get("LUSDT_FUNDED_PSET", "lusdt-reverse-funded-pset.json")
    if os.path.exists(funded_path):
        raise SystemExit(
            f"{funded_path} already exists; remove the stale wallet response before starting"
        )
    swap_index, master = swap_keys(net)
    claim_key = master.derive_swap_key(swap_index)
    preimage = master.derive_preimage(swap_index)

    # Passing the card's hash back is what holds the maker to these terms.
    card = (await api.get_reverse_pairs()).pairs.get("BTC", {}).get("L-USDT")
    if card is None:
        raise SystemExit("the maker does not advertise the BTC -> L-USDT reverse pair")
    check_limits(amount, card.limits)

    # Returns only a response whose invoice carries our amount and payment
    # hash, and whose lockup holds the pinned asset for our key. The maker does
    # not get to say which asset is L-USDT.
    response = await api.create_reverse_swap(
        sdk.CreateReverseRequest(
            _from=sdk.btc_chain_from_network(net),
            to=liquid,
            from_currency=sdk.Currency.BTC,
            to_currency=sdk.Currency.L_USDT,
            invoice_amount=amount,
            preimage_hash=preimage.sha256(),
            claim_public_key=claim_key.public(),
            pair_hash=card.hash,
            lusdt_asset_id=required_env("LUSDT_ASSET_ID"),
        )
    )
    # Our own chain tip, never the maker's: a nearly mature lockup is not one
    # to pay.
    sdk.validate_reverse_timeout_headroom(
        response, await chain.liquid_tip_height(), MIN_TIMEOUT_HEADROOM_BLOCKS
    )
    script = sdk.SwapScript.from_reverse(liquid, response, claim_key.public())
    saved = save_swap(net, swap_index, response)

    print(f"swap id:    {response.id}")
    print(f"swap index: {swap_index}  (never reuse it)")
    print(f"saved to:   {saved}")
    print(f"payout:     {response.onchain_amount} L-USDT units")
    print(f"\nPay this invoice ({amount} sat):\n\n{response.invoice}\n")
    print("Waiting for the maker's Liquid lockup to confirm.")
    await wait_for_status(api, response.id, "transaction.confirmed")

    quoted_fee_cap = card.fees.miner_fees.claim
    prepared = await script.prepare_liquid_claim(
        sdk.LiquidPsetParams(
            output_address=claim_address,
            max_fee=optional_int("MAX_CLAIM_FEE_SATS", quoted_fee_cap),
            quoted_fee_cap=quoted_fee_cap,
            swap_id=response.id,
            chain_client=chain,
            boltz_api=api,
        )
    )
    template = prepared.template()
    with open(template_path, "w") as file:
        json.dump(
            {
                "pset": template.pset,
                "swapInputIndex": template.swap_input_index,
                "paymentOutputIndex": template.payment_output_index,
                "swapAssetId": template.swap_asset_id,
                "policyAssetId": template.policy_asset_id,
                "amount": template.amount,
                "maxFee": template.max_fee,
                "paymentRequiresBlinding": template.payment_requires_blinding,
            },
            file,
            indent=2,
        )
    print(f"wallet request written to {template_path}; waiting for {funded_path}")

    # The wallet adds an L-BTC fee input, optional L-BTC change, and an
    # explicit fee output; blinds outputs when needed; signs only its inputs;
    # and returns the funded PSET plus the payout output's unblinded secrets.
    await wait_for_file(funded_path)
    with open(funded_path) as file:
        funded = json.load(file)
    secrets = funded["paymentOutputSecrets"]
    claim = prepared.finalize_claim(
        sdk.FundedLiquidPset(
            pset=funded["pset"],
            payment_output_secrets=sdk.LiquidOutputSecrets(
                asset_id=secrets["assetId"],
                value=int(secrets["value"]),
                asset_blinding_factor=secrets["assetBlindingFactor"],
                value_blinding_factor=secrets["valueBlindingFactor"],
            ),
        ),
        claim_key,
        preimage,
    )
    print(f"\nclaim broadcast: {await chain.broadcast_tx(claim)}")

    await wait_for_status(api, response.id, "invoice.settled")
    print("\nDone: the L-USDT was claimed to your wallet.")


if __name__ == "__main__":
    asyncio.run(main())
