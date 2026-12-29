//! `Debug` output that withholds credentials and blinding keys.

use super::*;

/// Renders a `swap_auth` field for `Debug` without printing it.
///
/// The credential is the taker's full capability over a swap, so a caller that
/// logs a whole create response — `log::debug!("{resp:?}")` — must not thereby
/// log the credential. Whether the maker issued one is still worth seeing, so
/// only the value is withheld.
///
/// The same wrapper covers a Liquid `blinding_key`: it is the private key
/// that unblinds the swap's confidential outputs, so a log line carrying it
/// gives the reader the amounts and assets behind every output it blinds.
/// [`crate::swaps::liquid::LiquidSwapScript`] already withholds it from
/// `Debug`, and the DTOs it is parsed from must not print what the script
/// hides.
struct RedactedSecret<'a>(&'a Option<String>);

impl std::fmt::Debug for RedactedSecret<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(_) => f.write_str("Some(<redacted>)"),
            None => f.write_str("None"),
        }
    }
}

/// Hand-written only to redact `swap_auth` and `blinding_key`; every other
/// field prints as the derive would. The exhaustive `let Self { .. }` is
/// load-bearing — a field added to the struct later fails to compile here
/// rather than silently going missing from the output.
impl std::fmt::Debug for CreateSubmarineResponse {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let Self {
            internal_hop,
            accept_zero_conf,
            address,
            bip21,
            claim_public_key,
            expected_amount,
            id,
            referral_id,
            swap_tree,
            timeout_block_height,
            blinding_key,
            asset_id,
            fee_asset_id,
            swap_auth,
            rgb,
        } = self;
        f.debug_struct("CreateSubmarineResponse")
            .field("internal_hop", internal_hop)
            .field("accept_zero_conf", accept_zero_conf)
            .field("address", address)
            .field("bip21", bip21)
            .field("claim_public_key", claim_public_key)
            .field("expected_amount", expected_amount)
            .field("id", id)
            .field("referral_id", referral_id)
            .field("swap_tree", swap_tree)
            .field("timeout_block_height", timeout_block_height)
            .field("blinding_key", &RedactedSecret(blinding_key))
            .field("asset_id", asset_id)
            .field("fee_asset_id", fee_asset_id)
            .field("swap_auth", &RedactedSecret(swap_auth))
            .field("rgb", rgb)
            .finish()
    }
}

/// Hand-written only to redact `blinding_key`; every other field prints as
/// the derive would. The exhaustive `let Self { .. }` is load-bearing — a
/// field added to the struct later fails to compile here rather than silently
/// going missing from the output.
impl std::fmt::Debug for ClaimDetails {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let Self {
            detail_type,
            tree,
            amount,
            key_index,
            transaction,
            lockup_address,
            server_public_key,
            timeout_block_height,
            blinding_key,
            preimage_hash,
        } = self;
        f.debug_struct("ClaimDetails")
            .field("detail_type", detail_type)
            .field("tree", tree)
            .field("amount", amount)
            .field("key_index", key_index)
            .field("transaction", transaction)
            .field("lockup_address", lockup_address)
            .field("server_public_key", server_public_key)
            .field("timeout_block_height", timeout_block_height)
            .field("blinding_key", &RedactedSecret(blinding_key))
            .field("preimage_hash", preimage_hash)
            .finish()
    }
}

/// Hand-written only to redact `blinding_key`; see [`ClaimDetails`].
impl std::fmt::Debug for RefundDetails {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let Self {
            detail_type,
            tree,
            amount,
            key_index,
            transaction,
            lockup_address,
            server_public_key,
            timeout_block_height,
            blinding_key,
        } = self;
        f.debug_struct("RefundDetails")
            .field("detail_type", detail_type)
            .field("tree", tree)
            .field("amount", amount)
            .field("key_index", key_index)
            .field("transaction", transaction)
            .field("lockup_address", lockup_address)
            .field("server_public_key", server_public_key)
            .field("timeout_block_height", timeout_block_height)
            .field("blinding_key", &RedactedSecret(blinding_key))
            .finish()
    }
}

/// Hand-written only to redact `swap_auth` and `blinding_key`; every other
/// field prints as the derive would. The exhaustive `let Self { .. }` is
/// load-bearing — a field added to the struct later fails to compile here
/// rather than silently going missing from the output.
impl std::fmt::Debug for CreateReverseResponse {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let Self {
            id,
            invoice,
            swap_tree,
            lockup_address,
            refund_public_key,
            timeout_block_height,
            onchain_amount,
            blinding_key,
            asset_id,
            fee_asset_id,
            swap_auth,
            rgb,
            claim_fee_output,
        } = self;
        f.debug_struct("CreateReverseResponse")
            .field("id", id)
            .field("invoice", invoice)
            .field("swap_tree", swap_tree)
            .field("lockup_address", lockup_address)
            .field("refund_public_key", refund_public_key)
            .field("timeout_block_height", timeout_block_height)
            .field("onchain_amount", onchain_amount)
            .field("blinding_key", &RedactedSecret(blinding_key))
            .field("asset_id", asset_id)
            .field("fee_asset_id", fee_asset_id)
            .field("swap_auth", &RedactedSecret(swap_auth))
            .field("rgb", rgb)
            .field("claim_fee_output", claim_fee_output)
            .finish()
    }
}

/// Hand-written only to redact `blinding_key`; every other field prints as
/// the derive would. The exhaustive `let Self { .. }` is load-bearing — a
/// field added to the struct later fails to compile here rather than silently
/// going missing from the output. `CreateChainResponse`'s own `Debug` goes
/// through this one for both legs.
impl std::fmt::Debug for ChainSwapDetails {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let Self {
            swap_tree,
            lockup_address,
            server_public_key,
            timeout_block_height,
            amount,
            blinding_key,
            refund_address,
            claim_address,
            bip21,
            asset_id,
            fee_asset_id,
            claim_fee_output,
        } = self;
        f.debug_struct("ChainSwapDetails")
            .field("swap_tree", swap_tree)
            .field("lockup_address", lockup_address)
            .field("server_public_key", server_public_key)
            .field("timeout_block_height", timeout_block_height)
            .field("amount", amount)
            .field("blinding_key", &RedactedSecret(blinding_key))
            .field("refund_address", refund_address)
            .field("claim_address", claim_address)
            .field("bip21", bip21)
            .field("asset_id", asset_id)
            .field("fee_asset_id", fee_asset_id)
            .field("claim_fee_output", claim_fee_output)
            .finish()
    }
}

/// Hand-written only to redact `swap_auth`; every other field prints as the
/// derive would. The exhaustive `let Self { .. }` is load-bearing — a field
/// added to the struct later fails to compile here rather than silently going
/// missing from the output.
impl std::fmt::Debug for CreateChainResponse {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let Self {
            id,
            claim_details,
            lockup_details,
            swap_auth,
        } = self;
        f.debug_struct("CreateChainResponse")
            .field("id", id)
            .field("claim_details", claim_details)
            .field("lockup_details", lockup_details)
            .field("swap_auth", &RedactedSecret(swap_auth))
            .finish()
    }
}

impl std::fmt::Debug for Cooperative<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cooperative")
            .field("swap_id", &self.swap_id)
            .field("signature", &self.signature)
            .field("swap_auth", &RedactedSecret(&self.swap_auth))
            .finish()
    }
}
