use bitcoin::{
    hashes::{hash160, Hash},
    hex::DisplayHex,
    key::rand::{rngs::OsRng, RngCore},
    secp256k1::Keypair,
    Amount, Witness, XOnlyPublicKey,
};
use elements::{
    confidential::{Asset, AssetBlindingFactor, Value, ValueBlindingFactor},
    pset::{Input as PsetInput, Output as PsetOutput, PartiallySignedTransaction},
    secp256k1_zkp::{Secp256k1, SecretKey},
    sighash::{Prevouts, SighashCache},
    taproot::{LeafVersion, TapLeafHash, TaprootBuilder, TaprootSpendInfo},
    Address, AssetIssuance, BlockHash, LockTime, OutPoint, RangeProof, SchnorrSig,
    SchnorrSighashType, Script, Sequence, SurjectionProof, Transaction, TxIn, TxInWitness, TxOut,
    TxOutSecrets, TxOutWitness,
};

const MAX_CALLER_FUNDED_PSET_BYTES: usize = 4 * 1024 * 1024;
const MAX_CALLER_FUNDED_INPUTS: usize = 128;
const MAX_CALLER_FUNDED_OUTPUTS: usize = 128;
// Elements Core's default minimum relay fee is 100 sat/kB, or 0.1 sat/vB.
const LIQUID_MIN_RELAY_FEE_DENOMINATOR: usize = 10;
use secp256k1_musig::{musig, Scalar};
use std::collections::HashSet;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::{fmt, str::FromStr};

use elements::encode::serialize;
use elements::secp256k1_zkp::Message;

use crate::util::{
    hex_to_bytes32, script_num_to_u32,
    secrets::{rng_32b, Preimage},
};

use crate::error::Error;

use super::{
    boltz::{
        BoltzApiClientV2, ChainSwapDetails, Cooperative, CreateReverseResponse,
        CreateSubmarineResponse, Side, SwapTree, SwapTxKind, SwapType, ToSign,
    },
    wrappers::{ClaimPolicy, SwapScriptCommon},
};
use crate::fees::{create_tx_with_fee, Fee};

use super::signing::{
    finish_musig, script_path_signature, KeypairSigner, MusigSession, SpendSigner,
};

/// A placeholder BIP340 signature (default sighash type, so 64 bytes), there
/// for the size of a transaction before it is signed.
const STUB_SIGNATURE: [u8; 64] = [0; 64];
use crate::network::{Currency, LiquidChain, LiquidClient};
use elements::bitcoin::PublicKey;
use elements::secp256k1_zkp::Keypair as ZKKeyPair;
use elements::{
    address::Address as EAddress,
    opcodes::all::*,
    script::{Builder as EBuilder, Instruction},
};

pub(crate) fn find_utxo(tx: &Transaction, script_pubkey: &Script) -> Option<(OutPoint, TxOut)> {
    for (vout, output) in tx.clone().output.into_iter().enumerate() {
        if output.script_pubkey == *script_pubkey {
            let outpoint = OutPoint::new(tx.txid(), vout as u32);
            return Some((outpoint, output));
        }
    }
    None
}

/// Swap and fee assets resolved for a Liquid response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiquidAssetContext {
    pub swap_asset: elements::AssetId,
    pub policy_asset: elements::AssetId,
}

impl LiquidAssetContext {
    /// Parse a swap/fee asset pair, preserving legacy responses only when both
    /// extensions are absent.
    pub fn from_asset_ids(
        asset_id: Option<&str>,
        fee_asset_id: Option<&str>,
    ) -> Result<Option<Self>, Error> {
        match (asset_id, fee_asset_id) {
            (None, None) => Ok(None),
            (Some(asset_id), Some(fee_asset_id)) => Ok(Some(Self {
                swap_asset: elements::AssetId::from_str(asset_id)?,
                policy_asset: elements::AssetId::from_str(fee_asset_id)?,
            })),
            _ => Err(Error::Protocol(
                "Liquid responses must provide assetId and feeAssetId together".to_string(),
            )),
        }
    }

    pub fn legacy_lbtc(network: LiquidChain) -> Self {
        let policy_asset = network.bitcoin();
        Self {
            swap_asset: policy_asset,
            policy_asset,
        }
    }

    /// The L-USDT asset context a create response has to match, rooted in
    /// something the maker does not control. No I/O: a caller can refuse a
    /// swap before fetching anything.
    ///
    /// The swap asset is the caller's `pinned_asset_id` when given, otherwise
    /// the network's [`LiquidChain::canonical_lusdt`]. On a network with a
    /// canonical id a pin has to equal it; on one without (testnet, regtest)
    /// the pin is required, as there is nothing else to trust. The policy
    /// asset is always the network's L-BTC. A pin equal to L-BTC is refused:
    /// that would not be a USDT swap.
    ///
    /// The maker's pair card is never a source for the asset: see
    /// [`Self::cross_check_pair_card`]. This is the same model as the
    /// caller-pinned RGB contract id in [`crate::swaps::rgb`], where the pair
    /// card does not identify the contract either.
    pub fn trusted_lusdt(
        network: LiquidChain,
        pinned_asset_id: Option<&str>,
    ) -> Result<Self, Error> {
        let pinned = pinned_asset_id
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(|id| {
                elements::AssetId::from_str(id).map_err(|_| {
                    Error::Protocol(format!("lusdt_asset_id is not a Liquid asset id: {id}"))
                })
            })
            .transpose()?;
        let swap_asset = match (pinned, network.canonical_lusdt()) {
            (Some(pinned), Some(canonical)) if pinned != canonical => {
                return Err(Error::Protocol(format!(
                    "lusdt_asset_id {pinned} is not the canonical L-USDT asset {canonical} on {network:?}"
                )));
            }
            (Some(pinned), _) => pinned,
            (None, Some(canonical)) => canonical,
            (None, None) => {
                return Err(Error::Protocol(format!(
                    "L-USDT on {network:?} has no canonical asset id: pin the deployment's asset with lusdt_asset_id"
                )));
            }
        };
        let policy_asset = network.bitcoin();
        if swap_asset == policy_asset {
            return Err(Error::Protocol(
                "lusdt_asset_id is the network's L-BTC, not a USDT asset".to_string(),
            ));
        }
        Ok(Self {
            swap_asset,
            policy_asset,
        })
    }

    /// Cross-check a trusted context against the assets the maker's pair card
    /// advertises (`None` when the caller fetched no card). A card naming
    /// another asset as L-USDT is refused; a card never supplies the asset.
    pub fn cross_check_pair_card(self, pair_card: Option<Self>) -> Result<Self, Error> {
        match pair_card {
            Some(card) if card != self => Err(Error::Protocol(format!(
                "the pair card advertises asset {} with fee asset {} as L-USDT, but the trusted L-USDT asset is {} with fee asset {}",
                card.swap_asset, card.policy_asset, self.swap_asset, self.policy_asset
            ))),
            _ => Ok(self),
        }
    }

    /// [`Self::trusted_lusdt`] for a swap between `from` and `to`: `None` when
    /// neither side is L-USDT, else the trusted context for the L-USDT side's
    /// Liquid network. No I/O, so a missing pin on testnet or regtest is
    /// refused before anything is fetched or posted.
    pub fn trusted_lusdt_for_swap(
        from: crate::network::Chain,
        to: crate::network::Chain,
        from_currency: Currency,
        to_currency: Currency,
        pinned_asset_id: Option<&str>,
    ) -> Result<Option<Self>, Error> {
        let side = match (from_currency, to_currency) {
            (Currency::LUsdt, _) => from,
            (_, Currency::LUsdt) => to,
            _ => return Ok(None),
        };
        let crate::network::Chain::Liquid(network) = side else {
            return Err(Error::Protocol(
                "L-USDT is a Liquid asset, not a Bitcoin one".to_string(),
            ));
        };
        Self::trusted_lusdt(network, pinned_asset_id).map(Some)
    }

    pub fn is_policy_asset_swap(self) -> bool {
        self.swap_asset == self.policy_asset
    }
}

/// Recover a Liquid HTLC output's secrets without pinning its asset.
///
/// V1 accepts either a fully explicit asset/value pair without a blinding key,
/// or a fully confidential pair with its blinding key. Mixed encodings are
/// rejected. An explicit output yields zero blinding factors, which is exactly
/// what the surjection and range proof construction expects for an unblinded
/// input.
pub(crate) fn unblind_swap_output(
    txout: &TxOut,
    blinding_key: Option<SecretKey>,
) -> Result<TxOutSecrets, Error> {
    match (&txout.asset, &txout.value, blinding_key) {
        (Asset::Explicit(asset), Value::Explicit(value), None) => Ok(TxOutSecrets {
            asset: *asset,
            asset_bf: AssetBlindingFactor::zero(),
            value: *value,
            value_bf: ValueBlindingFactor::zero(),
        }),
        (Asset::Confidential(_), Value::Confidential(_), Some(blinding_key)) => {
            Ok(txout.unblind(&Secp256k1::new(), blinding_key)?)
        }
        (Asset::Explicit(_), Value::Explicit(_), Some(_)) => Err(Error::Protocol(
            "Explicit Liquid swap output must not have a blinding key".to_string(),
        )),
        (Asset::Confidential(_), Value::Confidential(_), None) => Err(Error::Protocol(
            "Confidential Liquid swap output requires a blinding key".to_string(),
        )),
        _ => Err(Error::Protocol(
            "Mixed explicit/confidential Liquid swap output is unsupported".to_string(),
        )),
    }
}

/// Decode and validate a Liquid HTLC output for the expected swap asset.
pub fn decode_swap_output(
    txout: &TxOut,
    blinding_key: Option<SecretKey>,
    expected_asset: elements::AssetId,
) -> Result<TxOutSecrets, Error> {
    let secrets = unblind_swap_output(txout, blinding_key)?;
    if secrets.asset != expected_asset {
        return Err(Error::Protocol(format!(
            "Liquid swap asset mismatch: expected {expected_asset}, got {}",
            secrets.asset
        )));
    }
    Ok(secrets)
}

fn parse_output_address(address: &str, network: LiquidChain) -> Result<Address, Error> {
    Ok(Address::parse_with_params(address, network.into())?)
}

/// Liquid v2 swap script helper.
#[derive(Clone, PartialEq)]
pub struct LiquidSwapScript {
    pub swap_type: SwapType,
    pub side: Option<Side>,
    pub funding_addrs: Option<Address>,
    pub hashlock: hash160::Hash,
    pub receiver_pubkey: PublicKey,
    pub locktime: LockTime,
    pub sender_pubkey: PublicKey,
    pub blinding_key: Option<ZKKeyPair>,
    /// Explicit server asset ids; absent only for legacy L-BTC responses.
    pub asset_context: Option<LiquidAssetContext>,
    /// Exact amount expected at the swap HTLC output.
    pub expected_amount: u64,
}

/// Deprecated compatibility alias. Use [`LiquidSwapScript`].
#[deprecated(since = "0.4.2", note = "renamed to LiquidSwapScript")]
pub type LBtcSwapScript = LiquidSwapScript;

/// Wallet-neutral template for a caller-funded Liquid spend.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiquidPsetTemplate {
    pub pset: String,
    /// Index in this initial template. Wallets may insert inputs; finalization
    /// locates the protected swap input again by its pinned outpoint.
    pub swap_input_index: u32,
    /// Index in this initial template. Wallets may insert outputs; finalization
    /// locates the payout again by its pinned script and confidentiality intent.
    pub payment_output_index: u32,
    pub swap_asset_id: String,
    pub policy_asset_id: String,
    pub amount: u64,
    pub max_fee: u64,
    /// True when the payout address is confidential, which makes blinding the
    /// payment output the funding wallet's job: finalization requires that
    /// output to come back with confidential asset and value, a non-null nonce
    /// and an ECDH pubkey, and nothing else in this flow can supply them.
    ///
    /// A wallet that does not blind must rebuild the template against the
    /// unconfidential form of the address — which costs the confidentiality of
    /// that one output, and is the only way it can complete. Read this before
    /// funding: every other way of discovering it happens after the swap has
    /// been paid for.
    pub payment_requires_blinding: bool,
}

/// Unblinded data for the payment output returned by the caller's wallet.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiquidOutputSecrets {
    pub asset_id: String,
    pub value: u64,
    pub asset_blinding_factor: String,
    pub value_blinding_factor: String,
}

/// A wallet-funded, blinded and wallet-signed PSET ready for swap finalization.
///
/// The wallet is responsible for sourcing real, spendable chain inputs. The
/// offline finalizer verifies all supplied commitments and, when present, the
/// full `non_witness_utxo`, but cannot prove chain inclusion by itself.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FundedLiquidPset {
    pub pset: String,
    pub payment_output_secrets: LiquidOutputSecrets,
}

impl fmt::Debug for LiquidSwapScript {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LiquidSwapScript")
            .field("swap_type", &self.swap_type)
            .field("side", &self.side)
            .field("funding_addrs", &self.funding_addrs)
            .field("hashlock", &self.hashlock)
            .field("receiver_pubkey", &self.receiver_pubkey)
            .field("locktime", &self.locktime)
            .field("sender_pubkey", &self.sender_pubkey)
            .field("blinding_key", &"[REDACTED]")
            .field("asset_context", &self.asset_context)
            .field("expected_amount", &self.expected_amount)
            .finish()
    }
}

impl LiquidSwapScript {
    /// Create the struct for a submarine swap from boltz create response.
    pub fn submarine_from_swap_resp(
        create_swap_response: &CreateSubmarineResponse,
        our_pubkey: PublicKey,
    ) -> Result<Self, Error> {
        let claim_script =
            Script::from_hex_no_prefix(&create_swap_response.swap_tree.claim_leaf.output)?;
        let refund_script =
            Script::from_hex_no_prefix(&create_swap_response.swap_tree.refund_leaf.output)?;

        let claim_instructions = claim_script.instructions();
        let refund_instructions = refund_script.instructions();

        let mut last_op = OP_0NOTEQUAL;
        let mut hashlock = None;
        let mut locktime = None;

        for instruction in claim_instructions {
            match instruction {
                Ok(Instruction::PushBytes(bytes)) => {
                    if bytes.len() == 20 {
                        hashlock = Some(hash160::Hash::from_slice(bytes)?);
                    } else {
                        continue;
                    }
                }
                _ => continue,
            }
        }

        for instruction in refund_instructions {
            match instruction {
                Ok(Instruction::Op(opcode)) => last_op = opcode,
                Ok(Instruction::PushBytes(bytes)) => {
                    if last_op == OP_CHECKSIGVERIFY {
                        locktime = Some(LockTime::from_height(script_num_to_u32(bytes)?)?);
                    } else {
                        continue;
                    }
                }
                _ => continue,
            }
        }

        let hashlock =
            hashlock.ok_or_else(|| Error::Protocol("No hashlock provided".to_string()))?;

        let locktime =
            locktime.ok_or_else(|| Error::Protocol("No timelock provided".to_string()))?;
        if u64::from(locktime.to_consensus_u32()) != create_swap_response.timeout_block_height {
            return Err(Error::Protocol(format!(
                "Timelock mismatch: {},{}",
                locktime.to_consensus_u32(),
                create_swap_response.timeout_block_height
            )));
        }

        let funding_addrs = Address::from_str(&create_swap_response.address)?;

        let blinding_key = create_swap_response
            .blinding_key
            .as_deref()
            .map(|key| ZKKeyPair::from_seckey_str(&Secp256k1::new(), key))
            .transpose()?;
        let asset_context = LiquidAssetContext::from_asset_ids(
            create_swap_response.asset_id.as_deref(),
            create_swap_response.fee_asset_id.as_deref(),
        )?;

        let script = Self {
            swap_type: SwapType::Submarine,
            side: None,
            funding_addrs: Some(funding_addrs),
            hashlock,
            receiver_pubkey: create_swap_response.claim_public_key,
            locktime,
            sender_pubkey: our_pubkey,
            blinding_key,
            asset_context,
            expected_amount: create_swap_response.expected_amount,
        };
        script.validate_response_tree(&create_swap_response.swap_tree)?;
        Ok(script)
    }

    /// Create the struct for a reverse swap from boltz create response.
    pub fn reverse_from_swap_resp(
        reverse_response: &CreateReverseResponse,
        our_pubkey: PublicKey,
    ) -> Result<Self, Error> {
        let claim_script =
            Script::from_hex_no_prefix(&reverse_response.swap_tree.claim_leaf.output)?;
        let refund_script =
            Script::from_hex_no_prefix(&reverse_response.swap_tree.refund_leaf.output)?;

        let claim_instructions = claim_script.instructions();
        let refund_instructions = refund_script.instructions();

        let mut last_op = OP_0NOTEQUAL;
        let mut hashlock = None;
        let mut locktime = None;

        for instruction in claim_instructions {
            match instruction {
                Ok(Instruction::PushBytes(bytes)) => {
                    if bytes.len() == 20 {
                        hashlock = Some(hash160::Hash::from_slice(bytes)?);
                    } else {
                        continue;
                    }
                }
                _ => continue,
            }
        }

        for instruction in refund_instructions {
            match instruction {
                Ok(Instruction::Op(opcode)) => last_op = opcode,
                Ok(Instruction::PushBytes(bytes)) => {
                    if last_op == OP_CHECKSIGVERIFY {
                        locktime = Some(LockTime::from_height(script_num_to_u32(bytes)?)?);
                    } else {
                        continue;
                    }
                }
                _ => continue,
            }
        }

        let hashlock =
            hashlock.ok_or_else(|| Error::Protocol("No hashlock provided".to_string()))?;

        let locktime =
            locktime.ok_or_else(|| Error::Protocol("No timelock provided".to_string()))?;
        if locktime.to_consensus_u32() != reverse_response.timeout_block_height {
            return Err(Error::Protocol(format!(
                "Timelock mismatch: {},{}",
                locktime.to_consensus_u32(),
                reverse_response.timeout_block_height
            )));
        }

        let funding_addrs = Address::from_str(&reverse_response.lockup_address)?;

        let blinding_key = reverse_response
            .blinding_key
            .as_deref()
            .map(|key| ZKKeyPair::from_seckey_str(&Secp256k1::new(), key))
            .transpose()?;
        let asset_context = LiquidAssetContext::from_asset_ids(
            reverse_response.asset_id.as_deref(),
            reverse_response.fee_asset_id.as_deref(),
        )?;

        let script = Self {
            swap_type: SwapType::ReverseSubmarine,
            side: None,
            funding_addrs: Some(funding_addrs),
            hashlock,
            receiver_pubkey: our_pubkey,
            locktime,
            sender_pubkey: reverse_response.refund_public_key,
            blinding_key,
            asset_context,
            expected_amount: reverse_response.onchain_amount,
        };
        script.validate_response_tree(&reverse_response.swap_tree)?;
        Ok(script)
    }

    /// Create the struct for a chain swap from boltz create response.
    pub fn chain_from_swap_resp(
        side: Side,
        chain_swap_details: ChainSwapDetails,
        our_pubkey: PublicKey,
    ) -> Result<Self, Error> {
        let response_tree = chain_swap_details.swap_tree.clone();
        let claim_script =
            Script::from_hex_no_prefix(&chain_swap_details.swap_tree.claim_leaf.output)?;
        let refund_script =
            Script::from_hex_no_prefix(&chain_swap_details.swap_tree.refund_leaf.output)?;

        let claim_instructions = claim_script.instructions();
        let refund_instructions = refund_script.instructions();

        let mut last_op = OP_0NOTEQUAL;
        let mut hashlock = None;
        let mut locktime = None;

        for instruction in claim_instructions {
            match instruction {
                Ok(Instruction::PushBytes(bytes)) => {
                    if bytes.len() == 20 {
                        hashlock = Some(hash160::Hash::from_slice(bytes)?);
                    } else {
                        continue;
                    }
                }
                _ => continue,
            }
        }

        for instruction in refund_instructions {
            match instruction {
                Ok(Instruction::Op(opcode)) => last_op = opcode,
                Ok(Instruction::PushBytes(bytes)) => {
                    if last_op == OP_CHECKSIGVERIFY {
                        locktime = Some(LockTime::from_height(script_num_to_u32(bytes)?)?);
                    } else {
                        continue;
                    }
                }
                _ => continue,
            }
        }

        let hashlock =
            hashlock.ok_or_else(|| Error::Protocol("No hashlock provided".to_string()))?;

        let locktime =
            locktime.ok_or_else(|| Error::Protocol("No timelock provided".to_string()))?;
        if locktime.to_consensus_u32() != chain_swap_details.timeout_block_height {
            return Err(Error::Protocol(format!(
                "Timelock mismatch: {},{}",
                locktime.to_consensus_u32(),
                chain_swap_details.timeout_block_height
            )));
        }

        let funding_addrs = Address::from_str(&chain_swap_details.lockup_address)?;

        let (sender_pubkey, receiver_pubkey) = match side {
            Side::Lockup => (our_pubkey, chain_swap_details.server_public_key),
            Side::Claim => (chain_swap_details.server_public_key, our_pubkey),
        };

        let blinding_key = chain_swap_details
            .blinding_key
            .as_deref()
            .map(|key| ZKKeyPair::from_seckey_str(&Secp256k1::new(), key))
            .transpose()?;
        let asset_context = LiquidAssetContext::from_asset_ids(
            chain_swap_details.asset_id.as_deref(),
            chain_swap_details.fee_asset_id.as_deref(),
        )?;

        let script = Self {
            swap_type: SwapType::Chain,
            side: Some(side),
            funding_addrs: Some(funding_addrs),
            hashlock,
            receiver_pubkey,
            locktime,
            sender_pubkey,
            blinding_key,
            asset_context,
            expected_amount: chain_swap_details.amount,
        };
        script.validate_response_tree(&response_tree)?;
        Ok(script)
    }

    /// Require the wire tree itself to be the canonical script tree implied by
    /// the parsed swap fields. Parsing only the interesting pushes is unsafe:
    /// trailing opcodes, alternate encodings, or a different leaf version can
    /// preserve those pushes while committing the server address to a tree the
    /// SDK would not actually spend.
    pub(crate) fn validate_response_tree(&self, response_tree: &SwapTree) -> Result<(), Error> {
        let leaf_version = LeafVersion::default().as_u8();
        if response_tree.claim_leaf.version != leaf_version
            || response_tree.refund_leaf.version != leaf_version
        {
            return Err(Error::Protocol(format!(
                "Liquid swap tree must use leaf version {leaf_version:#04x}"
            )));
        }

        let claim = Script::from_hex_no_prefix(&response_tree.claim_leaf.output)?;
        let refund = Script::from_hex_no_prefix(&response_tree.refund_leaf.output)?;
        if claim != self.claim_script() || refund != self.refund_script() {
            return Err(Error::Protocol(
                "Liquid swap tree contains non-canonical claim or refund script".to_string(),
            ));
        }
        Ok(())
    }

    fn claim_script(&self) -> Script {
        match self.swap_type {
            SwapType::Submarine => EBuilder::new()
                .push_opcode(OP_HASH160)
                .push_slice(self.hashlock.as_byte_array())
                .push_opcode(OP_EQUALVERIFY)
                .push_slice(&self.receiver_pubkey.inner.x_only_public_key().0.serialize())
                .push_opcode(OP_CHECKSIG)
                .into_script(),

            SwapType::ReverseSubmarine | SwapType::Chain => EBuilder::new()
                .push_opcode(OP_SIZE)
                .push_int(32)
                .push_opcode(OP_EQUALVERIFY)
                .push_opcode(OP_HASH160)
                .push_slice(self.hashlock.as_byte_array())
                .push_opcode(OP_EQUALVERIFY)
                .push_slice(&self.receiver_pubkey.inner.x_only_public_key().0.serialize())
                .push_opcode(OP_CHECKSIG)
                .into_script(),
        }
    }

    fn refund_script(&self) -> Script {
        // Refund scripts are same for all swap types
        EBuilder::new()
            .push_slice(&self.sender_pubkey.inner.x_only_public_key().0.serialize())
            .push_opcode(OP_CHECKSIGVERIFY)
            .push_int(self.locktime.to_consensus_u32().into())
            .push_opcode(OP_CLTV)
            .into_script()
    }

    pub fn musig_keyagg_cache(&self) -> musig::KeyAggCache {
        let [a, b] = convert_pubkeys_for_musig(&self.musig_pubkeys());
        musig::KeyAggCache::new(&[&a, &b])
    }

    /// The two keys of the key path, in aggregation order.
    fn musig_pubkeys(&self) -> [elements::secp256k1_zkp::PublicKey; 2] {
        match (self.swap_type, self.side.clone()) {
            (SwapType::ReverseSubmarine, _) | (SwapType::Chain, Some(Side::Claim)) => {
                [self.sender_pubkey.inner, self.receiver_pubkey.inner]
            }
            (SwapType::Submarine, _) | (SwapType::Chain, _) => {
                [self.receiver_pubkey.inner, self.sender_pubkey.inner]
            }
        }
    }

    /// The MuSig2 session that signs `sighash` on the key path.
    pub(crate) fn musig_session(&self, sighash: [u8; 32]) -> Result<MusigSession, Error> {
        Ok(MusigSession {
            pubkeys: self.musig_pubkeys(),
            tweak: *self.taproot_spendinfo()?.tap_tweak().as_byte_array(),
            sighash,
        })
    }

    /// Internally used to convert struct into a bitcoin::Script type
    fn taproot_spendinfo(&self) -> Result<TaprootSpendInfo, Error> {
        let secp = Secp256k1::new();

        // Setup Key Aggregation cache
        let key_agg_cache = self.musig_keyagg_cache();

        // Construct the Taproot
        let internal_key = key_agg_cache.agg_pk();

        let taproot_builder = TaprootBuilder::new();

        let taproot_builder =
            taproot_builder.add_leaf_with_ver(1, self.claim_script(), LeafVersion::default())?;
        let taproot_builder =
            taproot_builder.add_leaf_with_ver(1, self.refund_script(), LeafVersion::default())?;

        let taproot_spend_info =
            taproot_builder.finalize(&secp, convert_xonly_key(internal_key))?;

        // Verify taproot construction
        if let Some(funding_addrs) = &self.funding_addrs {
            let claim_key = taproot_spend_info.output_key();

            let lockup_spk = funding_addrs.script_pubkey();

            let pubkey_instruction = lockup_spk
                .instructions()
                .last()
                .ok_or(Error::Protocol(
                    "Script should contain at least one instruction".to_string(),
                ))?
                .map_err(|_| Error::Protocol("Failed to parse script instruction".to_string()))?;

            let lockup_xonly_pubkey_bytes = pubkey_instruction.push_bytes().ok_or(
                Error::Protocol("Expected push bytes instruction for pubkey".to_string()),
            )?;

            let lockup_xonly_pubkey = XOnlyPublicKey::from_slice(lockup_xonly_pubkey_bytes)?;

            if lockup_xonly_pubkey != claim_key.into_inner() {
                return Err(Error::Protocol(format!(
                    "Taproot construction Failed. Lockup Pubkey: {lockup_xonly_pubkey}, Claim Pubkey {claim_key:?}"
                )));
            }

            log::info!("Taproot creation and verification success!");
        }

        Ok(taproot_spend_info)
    }

    pub fn resolved_asset_context(&self, network: LiquidChain) -> LiquidAssetContext {
        self.asset_context
            .unwrap_or_else(|| LiquidAssetContext::legacy_lbtc(network))
    }

    pub fn requires_caller_funded_pset(&self) -> bool {
        self.asset_context
            .is_some_and(|context| !context.is_policy_asset_swap())
    }

    pub(crate) fn validate_currency(
        &self,
        network: LiquidChain,
        currency: Currency,
        expected_context: Option<LiquidAssetContext>,
    ) -> Result<(), Error> {
        let context = self.resolved_asset_context(network);
        match currency {
            Currency::LBtc
                if context.swap_asset == network.bitcoin()
                    && context.policy_asset == network.bitcoin() =>
            {
                Ok(())
            }
            // `expected_context` is what the caller trusts (see
            // `LiquidAssetContext::trusted_lusdt`). Where the network has a
            // canonical L-USDT, the response has to carry it whatever the
            // caller passed, so a raw caller that hands a pair-card context
            // straight through is still refused a substituted asset.
            Currency::LUsdt
                if self.asset_context.is_some()
                    && expected_context.is_some_and(|expected| expected == context)
                    && network
                        .canonical_lusdt()
                        .is_none_or(|canonical| canonical == context.swap_asset)
                    && context.swap_asset != context.policy_asset
                    && context.policy_asset == network.bitcoin()
                    && self.blinding_key.is_none() =>
            {
                Ok(())
            }
            Currency::Btc => Err(Error::Protocol(
                "BTC is not a valid Liquid swap currency".to_string(),
            )),
            _ => Err(Error::Protocol(format!(
                "Liquid response assets do not match requested currency {currency}"
            ))),
        }
    }

    /// Get the taproot address for the swap script. The address is
    /// confidential only when the response supplied a blinding key.
    pub fn to_address(&self, network: LiquidChain) -> Result<EAddress, Error> {
        let taproot_spend_info = self.taproot_spendinfo()?;

        Ok(EAddress::p2tr(
            &Secp256k1::new(),
            taproot_spend_info.internal_key(),
            taproot_spend_info.merkle_root(),
            self.blinding_key.as_ref().map(ZKKeyPair::public_key),
            network.into(),
        ))
    }

    pub fn validate_address(&self, chain: LiquidChain, address: String) -> Result<(), Error> {
        let provided = Address::parse_with_params(&address, chain.into())?;
        match (
            provided.blinding_pubkey.is_some(),
            self.blinding_key.is_some(),
        ) {
            (true, false) => {
                return Err(Error::Protocol(
                    "Confidential Liquid address requires a blinding key".to_string(),
                ));
            }
            (false, true) => {
                return Err(Error::Protocol(
                    "Explicit Liquid address must not include a blinding key".to_string(),
                ));
            }
            _ => {}
        }

        let to_address = self.to_address(chain)?;
        if to_address == provided {
            Ok(())
        } else {
            Err(Error::Protocol("Script/LockupAddress Mismatch".to_string()))
        }
    }

    pub(crate) fn blinding_secret(&self) -> Option<SecretKey> {
        self.blinding_key.as_ref().map(ZKKeyPair::secret_key)
    }

    fn select_utxo(
        &self,
        candidates: impl IntoIterator<Item = (OutPoint, TxOut)>,
        network: LiquidChain,
        expected_txid: Option<elements::Txid>,
        tx_kind: SwapTxKind,
    ) -> Result<Option<(OutPoint, TxOut)>, Error> {
        let address = self.to_address(network)?;
        let context = self.resolved_asset_context(network);
        // Exact amounts are part of the security contract for claims, which
        // reveal the preimage. A refund reveals nothing and pays the sender's
        // own address, so it takes back whatever positive amount actually
        // reached the correctly identified HTLC, of any asset.
        let require_exact_amount = tx_kind == SwapTxKind::Claim;
        let mut first_validation_error = None;
        // A refund prefers the output of the quoted amount and otherwise takes
        // the largest, so a small output someone else sent to the address
        // does not stand in for the deposit.
        let mut largest: Option<(u64, OutPoint, TxOut)> = None;

        for (outpoint, output) in candidates {
            if output.script_pubkey != address.script_pubkey()
                || expected_txid.is_some_and(|txid| outpoint.txid != txid)
            {
                continue;
            }

            match decode_swap_output(&output, self.blinding_secret(), context.swap_asset) {
                Ok(secrets) if secrets.value == self.expected_amount => {
                    return Ok(Some((outpoint, output)));
                }
                Ok(secrets) if !require_exact_amount && secrets.value > 0 => {
                    if largest
                        .as_ref()
                        .is_none_or(|(value, ..)| secrets.value > *value)
                    {
                        largest = Some((secrets.value, outpoint, output));
                    }
                }
                Ok(secrets) => {
                    first_validation_error.get_or_insert_with(|| {
                        Error::Protocol(format!(
                            "Liquid swap amount mismatch: expected {}, got {}",
                            self.expected_amount, secrets.value
                        ))
                    });
                }
                Err(error) => {
                    first_validation_error.get_or_insert(error);
                }
            }
        }

        if let Some((_, outpoint, output)) = largest {
            Ok(Some((outpoint, output)))
        } else if let Some(error) = first_validation_error {
            Err(error)
        } else {
            Ok(None)
        }
    }

    /// Fetch utxo for script from Electrum
    pub async fn fetch_utxo<LC: LiquidClient + ?Sized>(
        &self,
        liquid_client: &LC,
    ) -> Result<Option<(OutPoint, TxOut)>, Error> {
        self.fetch_utxo_for_kind(liquid_client, SwapTxKind::Claim)
            .await
    }

    async fn fetch_utxo_for_kind<LC: LiquidClient + ?Sized>(
        &self,
        liquid_client: &LC,
        tx_kind: SwapTxKind,
    ) -> Result<Option<(OutPoint, TxOut)>, Error> {
        let address = self.to_address(liquid_client.network())?;
        let candidates = liquid_client.get_address_utxos(&address).await?;
        self.select_utxo(candidates, liquid_client.network(), None, tx_kind)
    }

    pub(crate) async fn fetch_swap_utxo<LC: LiquidClient + ?Sized>(
        &self,
        lockup_tx: Option<&Transaction>,
        liquid_client: &LC,
        kaleidoswap: &BoltzApiClientV2,
        swap_id: &str,
        tx_kind: SwapTxKind,
    ) -> Result<(OutPoint, TxOut), Error> {
        let utxo = match lockup_tx {
            Some(tx) => self.find_utxo(tx, liquid_client.network(), tx_kind).await,
            None => match (
                self.fetch_utxo_for_kind(liquid_client, tx_kind.clone())
                    .await,
                tx_kind,
            ) {
                (Ok(Some(r)), _) => Ok(r),
                (Ok(None), SwapTxKind::Claim) => Err(Error::Protocol(
                    "Lockup UTXO not yet visible to the chain client".to_string(),
                )),
                (Err(e), SwapTxKind::Claim) => Err(e),
                (Ok(None) | Err(_), SwapTxKind::Refund) => {
                    self.fetch_confirmed_lockup_utxo_boltz(liquid_client, kaleidoswap, swap_id)
                        .await
                }
            },
        }?;
        Ok(utxo)
    }

    pub(crate) async fn find_utxo(
        &self,
        tx: &Transaction,
        network: LiquidChain,
        tx_kind: SwapTxKind,
    ) -> Result<(OutPoint, TxOut), Error> {
        let candidates = tx
            .output
            .iter()
            .cloned()
            .enumerate()
            .map(|(vout, output)| (OutPoint::new(tx.txid(), vout as u32), output));
        self.select_utxo(candidates, network, Some(tx.txid()), tx_kind)?
            .ok_or(Error::Protocol(
                "No Liquid UTXO matched script, asset, amount, and transaction".to_string(),
            ))
    }

    /// Fetch utxo for script from BoltzApi
    pub async fn fetch_lockup_utxo_boltz(
        &self,
        network: LiquidChain,
        kaleidoswap: &BoltzApiClientV2,
        swap_id: &str,
        tx_kind: SwapTxKind,
    ) -> Result<(OutPoint, TxOut), Error> {
        let tx = self
            .fetch_lockup_tx_boltz(kaleidoswap, swap_id, tx_kind.clone())
            .await?;
        self.find_utxo(&tx, network, tx_kind).await
    }

    /// Refund fallback: take the lockup txid from the maker, then read the
    /// lockup output from the chain client's copy of that transaction.
    ///
    /// "Confirmed" means the chain client returns the transaction by its txid,
    /// so a mempool transaction passes; it does not wait for a block.
    pub(crate) async fn fetch_confirmed_lockup_utxo_boltz<LC: LiquidClient + ?Sized>(
        &self,
        liquid_client: &LC,
        kaleidoswap: &BoltzApiClientV2,
        swap_id: &str,
    ) -> Result<(OutPoint, TxOut), Error> {
        let boltz_tx = self
            .fetch_lockup_tx_boltz(kaleidoswap, swap_id, SwapTxKind::Refund)
            .await?;
        self.confirm_lockup_tx(&boltz_tx, liquid_client).await
    }

    pub(crate) async fn confirm_lockup_tx<LC: LiquidClient + ?Sized>(
        &self,
        boltz_tx: &Transaction,
        liquid_client: &LC,
    ) -> Result<(OutPoint, TxOut), Error> {
        let txid = boltz_tx.txid();
        let tx = liquid_client.get_tx(txid).await?;
        if tx.txid() != txid {
            return Err(Error::Protocol(format!(
                "Chain client returned a different transaction for lockup {txid}"
            )));
        }
        self.find_utxo(&tx, liquid_client.network(), SwapTxKind::Refund)
            .await
    }

    async fn fetch_lockup_tx_boltz(
        &self,
        kaleidoswap: &BoltzApiClientV2,
        swap_id: &str,
        tx_kind: SwapTxKind,
    ) -> Result<Transaction, Error> {
        let (expected_txid, hex) = match self.swap_type {
            SwapType::Chain => match tx_kind {
                SwapTxKind::Claim => {
                    let transaction = kaleidoswap
                        .get_chain_txs(swap_id)
                        .await?
                        .server_lock
                        .ok_or(Error::Protocol(
                            "No server_lock transaction for Chain Swap available".to_string(),
                        ))?
                        .transaction;
                    (transaction.id, transaction.hex)
                }
                SwapTxKind::Refund => {
                    let transaction = kaleidoswap
                        .get_chain_txs(swap_id)
                        .await?
                        .user_lock
                        .ok_or(Error::Protocol(
                            "No user_lock transaction for Chain Swap available".to_string(),
                        ))?
                        .transaction;
                    (transaction.id, transaction.hex)
                }
            },
            SwapType::ReverseSubmarine => {
                let transaction = kaleidoswap.get_reverse_tx(swap_id).await?;
                (transaction.id, transaction.hex)
            }
            SwapType::Submarine => {
                let transaction = kaleidoswap.get_submarine_tx(swap_id).await?;
                (transaction.id, transaction.hex)
            }
        };
        let hex = hex.ok_or(Error::Hex(
            "No transaction hex found in boltz response".to_string(),
        ))?;
        let expected_txid = elements::Txid::from_str(&expected_txid)
            .map_err(|e| Error::Protocol(format!("Invalid lockup transaction ID: {e}")))?;
        let tx: Transaction = elements::encode::deserialize(&hex::decode(hex)?)?;
        let actual_txid = tx.txid();
        if actual_txid != expected_txid {
            return Err(Error::Protocol(format!(
                "Lockup transaction ID mismatch: {actual_txid},{expected_txid}"
            )));
        }
        Ok(tx)
    }

    // Get the chain genesis hash. Requires for sighash calculation
    pub async fn genesis_hash<LC: LiquidClient>(
        &self,
        liquid_client: &LC,
    ) -> Result<BlockHash, Error> {
        liquid_client.get_genesis_hash().await
    }
}

#[derive(Clone)]
struct LiquidClaimContext {
    client: Arc<dyn LiquidClient>,
    policy: ClaimPolicy,
    finalized: Arc<AtomicBool>,
}

struct ValidatedLiquidPset {
    tx: Transaction,
    swap_input_index: usize,
    prevouts: Vec<TxOut>,
}

impl fmt::Debug for LiquidClaimContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LiquidClaimContext")
            .field("network", &self.client.network())
            .field("policy", &self.policy)
            .field("finalized", &self.finalized.load(Ordering::Acquire))
            .finish()
    }
}

/// Immutable swap intent used to validate and finalize a caller-funded PSET.
///
/// The wallet never gets authority to change the swap outpoint, payment script,
/// swap amount, asset ids, timeout mode, genesis hash, or effective fee cap.
/// Claims also retain their trusted chain client and policy so finalization can
/// re-establish claimability after the funding wallet returns the PSET.
#[derive(Debug, Clone)]
pub struct PreparedLiquidSpend {
    kind: SwapTxKind,
    swap_script: LiquidSwapScript,
    funding_outpoint: OutPoint,
    funding_utxo: TxOut,
    payment_script: Script,
    payment_blinding_key: Option<PublicKey>,
    genesis_hash: BlockHash,
    asset_context: LiquidAssetContext,
    amount: u64,
    max_fee: u64,
    template: LiquidPsetTemplate,
    claim_context: Option<LiquidClaimContext>,
}

impl PreparedLiquidSpend {
    /// Construct a caller-funded refund intent. Claims must use
    /// [`crate::swaps::SwapScript::prepare_liquid_claim`] so their trusted
    /// chain client and claim policy remain available at finalization.
    pub fn new(
        kind: SwapTxKind,
        swap_script: LiquidSwapScript,
        output_address: &str,
        funding_outpoint: OutPoint,
        funding_utxo: TxOut,
        genesis_hash: BlockHash,
        max_fee: u64,
    ) -> Result<Self, Error> {
        if kind == SwapTxKind::Claim {
            return Err(Error::Protocol(
                "Caller-funded Liquid claims must be prepared with SwapScript::prepare_liquid_claim"
                    .to_string(),
            ));
        }
        Self::new_inner(
            kind,
            swap_script,
            output_address,
            (funding_outpoint, funding_utxo),
            genesis_hash,
            max_fee,
            None,
        )
    }

    pub(crate) fn new_claim(
        swap_script: LiquidSwapScript,
        output_address: &str,
        (funding_outpoint, funding_utxo): (OutPoint, TxOut),
        genesis_hash: BlockHash,
        max_fee: u64,
        client: Arc<dyn LiquidClient>,
        policy: ClaimPolicy,
    ) -> Result<Self, Error> {
        Self::new_inner(
            SwapTxKind::Claim,
            swap_script,
            output_address,
            (funding_outpoint, funding_utxo),
            genesis_hash,
            max_fee,
            Some(LiquidClaimContext {
                client,
                policy,
                finalized: Arc::new(AtomicBool::new(false)),
            }),
        )
    }

    fn new_inner(
        kind: SwapTxKind,
        swap_script: LiquidSwapScript,
        output_address: &str,
        (funding_outpoint, funding_utxo): (OutPoint, TxOut),
        genesis_hash: BlockHash,
        max_fee: u64,
        claim_context: Option<LiquidClaimContext>,
    ) -> Result<Self, Error> {
        if !swap_script.requires_caller_funded_pset() {
            return Err(Error::Protocol(
                "Caller-funded PSET spends are only available for non-policy Liquid assets"
                    .to_string(),
            ));
        }
        match kind {
            SwapTxKind::Claim if swap_script.swap_type == SwapType::Submarine => {
                return Err(Error::Protocol(
                    "Claim transactions cannot be constructed for Submarine swaps.".to_string(),
                ));
            }
            SwapTxKind::Refund if swap_script.swap_type == SwapType::ReverseSubmarine => {
                return Err(Error::Protocol(
                    "Refund transactions cannot be constructed for Reverse swaps.".to_string(),
                ));
            }
            _ => {}
        }

        let asset_context = swap_script.asset_context.ok_or_else(|| {
            Error::Protocol("Caller-funded PSET requires explicit Liquid asset ids".to_string())
        })?;
        let secrets = decode_swap_output(
            &funding_utxo,
            swap_script.blinding_secret(),
            asset_context.swap_asset,
        )?;
        // A prevout travels through a PSET as its asset, value, nonce and
        // script only — `PSET_IN_WITNESS_UTXO` has nowhere to carry the range
        // and surjection proofs a confidential lockup is fetched with, so the
        // wallet cannot hand them back. The secrets have been read out of them
        // already; keep the form the funded PSET can be compared against.
        let funding_utxo = TxOut {
            witness: TxOutWitness::default(),
            ..funding_utxo
        };
        if swap_script
            .funding_addrs
            .as_ref()
            .is_some_and(|address| address.script_pubkey() != funding_utxo.script_pubkey)
        {
            return Err(Error::Protocol(
                "Liquid swap witness_utxo does not pay the expected swap script".to_string(),
            ));
        }
        let amount_ok = match kind {
            SwapTxKind::Claim => secrets.value == swap_script.expected_amount,
            SwapTxKind::Refund => secrets.value > 0,
        };
        if !amount_ok {
            return Err(Error::Protocol(format!(
                "Liquid swap amount mismatch: expected {}, got {}",
                swap_script.expected_amount, secrets.value
            )));
        }
        let output_address = Address::from_str(output_address)?;
        let payment_script = output_address.script_pubkey();
        let payment_blinding_key = output_address.blinding_pubkey.map(PublicKey::new);
        if max_fee == 0 {
            return Err(Error::Protocol(
                "Liquid fee cap must be greater than zero".to_string(),
            ));
        }

        let lock_time = match kind {
            SwapTxKind::Claim => LockTime::ZERO,
            SwapTxKind::Refund => swap_script.locktime,
        };
        let unsigned = Transaction {
            version: 2,
            lock_time,
            input: vec![TxIn {
                previous_output: funding_outpoint,
                is_pegin: false,
                script_sig: Script::new(),
                sequence: Sequence::ZERO,
                asset_issuance: AssetIssuance::default(),
                witness: TxInWitness::default(),
            }],
            output: vec![TxOut {
                asset: Asset::Explicit(asset_context.swap_asset),
                value: Value::Explicit(secrets.value),
                nonce: output_address
                    .blinding_pubkey
                    .map(elements::confidential::Nonce::from)
                    .unwrap_or_default(),
                script_pubkey: payment_script.clone(),
                witness: TxOutWitness::default(),
            }],
        };
        let mut pset = PartiallySignedTransaction::from_tx(unsigned);
        // This template exists to be funded by its caller: the wallet adds an
        // L-BTC input to pay the Elements fee, plus change and fee outputs.
        // BIP-370 gates exactly that on PSBT_GLOBAL_TX_MODIFIABLE, and
        // `from_tx` leaves it unset — which every parser reads as "nothing may
        // be added", so libwally refuses the caller's first `add_tx_input`
        // with a bare EINVAL. Bit 0 is Inputs Modifiable, bit 1 Outputs
        // Modifiable; a caller-funded PSET needs both.
        //
        // Nothing clears these afterwards. BIP-370 has a signer clear Inputs
        // and Outputs Modifiable when it adds a SIGHASH_ALL signature, and
        // libwally does not enforce that today — but a stricter wallet would
        // be within its rights to refuse to sign while they are still set, so
        // this is the place to look if one ever does.
        pset.global.tx_data.tx_modifiable = Some(0b011);
        if payment_blinding_key.is_some() {
            // A PSET output with a blinding key must carry a valid index. The
            // wallet replaces this placeholder with one of its fee inputs
            // before blinding; finalization re-derives output indices.
            pset.outputs_mut()[0].blinder_index = Some(0);
        }
        let swap_input = &mut pset.inputs_mut()[0];
        // `Input::from_txin` copies the unsigned input's empty script_sig and
        // empty witness into PSBT_IN_FINAL_SCRIPTSIG and
        // PSBT_IN_FINAL_SCRIPTWITNESS, which declares the input already
        // finalized — with a zero-length scriptSig. libwally and Elements Core
        // both refuse to parse that, so the template says "not finalized" by
        // leaving those keys out entirely.
        swap_input.final_script_sig = None;
        swap_input.final_script_witness = None;
        swap_input.witness_utxo = Some(funding_utxo.clone());
        describe_input_for_wallet(swap_input, &funding_utxo, &secrets)?;

        let template = LiquidPsetTemplate {
            pset: pset.to_string(),
            swap_input_index: 0,
            payment_output_index: 0,
            swap_asset_id: asset_context.swap_asset.to_string(),
            policy_asset_id: asset_context.policy_asset.to_string(),
            amount: secrets.value,
            max_fee,
            payment_requires_blinding: payment_blinding_key.is_some(),
        };

        Ok(Self {
            kind,
            swap_script,
            funding_outpoint,
            funding_utxo,
            payment_script,
            payment_blinding_key,
            genesis_hash,
            asset_context,
            amount: secrets.value,
            max_fee,
            template,
            claim_context,
        })
    }

    pub fn template(&self) -> LiquidPsetTemplate {
        self.template.clone()
    }

    /// Validate the funded PSET, recheck the lockup, and add the claim witness.
    /// A successful prepared claim can be finalized only once across clones.
    pub async fn finalize_claim(
        &self,
        funded: FundedLiquidPset,
        keys: &Keypair,
        preimage: &Preimage,
    ) -> Result<Transaction, Error> {
        if self.kind != SwapTxKind::Claim {
            return Err(Error::Protocol(
                "Cannot finalize a claim from a refund spend".to_string(),
            ));
        }
        let preimage = preimage.bytes.ok_or_else(|| {
            Error::Protocol(
                "Preimage bytes not available - cannot claim without actual preimage".to_string(),
            )
        })?;
        if hash160::Hash::hash(&preimage) != self.swap_script.hashlock {
            return Err(Error::Protocol(
                "Claim preimage does not match the swap hashlock".to_string(),
            ));
        }
        let claim_context = self.claim_context.as_ref().ok_or_else(|| {
            Error::Protocol(
                "Caller-funded Liquid claim is missing its trusted finalization context"
                    .to_string(),
            )
        })?;
        if claim_context.finalized.load(Ordering::Acquire) {
            return Err(Error::Protocol(
                "Prepared Liquid claim has already been finalized".to_string(),
            ));
        }
        let validated = self.validate_finalization(funded, keys)?;
        claim_context
            .policy
            .ensure_liquid_claimable(
                claim_context.client.as_ref(),
                &self.funding_outpoint,
                &self.funding_utxo.script_pubkey,
                self.swap_script.locktime,
            )
            .await?;
        claim_context
            .finalized
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| {
                Error::Protocol("Prepared Liquid claim has already been finalized".to_string())
            })?;

        let finalized = self.finalize_validated(validated, keys, Some(preimage.to_vec()));
        if finalized.is_err() {
            claim_context.finalized.store(false, Ordering::Release);
        }
        finalized
    }

    pub fn finalize_refund(
        &self,
        funded: FundedLiquidPset,
        keys: &Keypair,
    ) -> Result<Transaction, Error> {
        if self.kind != SwapTxKind::Refund {
            return Err(Error::Protocol(
                "Cannot finalize a refund from a claim spend".to_string(),
            ));
        }
        self.finalize(funded, keys, None)
    }

    fn finalize(
        &self,
        funded: FundedLiquidPset,
        keys: &Keypair,
        preimage: Option<Vec<u8>>,
    ) -> Result<Transaction, Error> {
        let validated = self.validate_finalization(funded, keys)?;
        self.finalize_validated(validated, keys, preimage)
    }

    fn validate_finalization(
        &self,
        funded: FundedLiquidPset,
        keys: &Keypair,
    ) -> Result<ValidatedLiquidPset, Error> {
        let expected_pubkey = match self.kind {
            SwapTxKind::Claim => self.swap_script.receiver_pubkey.inner,
            SwapTxKind::Refund => self.swap_script.sender_pubkey.inner,
        };
        if keys.public_key().serialize() != expected_pubkey.serialize() {
            return Err(Error::Protocol(
                "Liquid finalization key does not match the swap spend path".to_string(),
            ));
        }
        if funded.pset.len() > MAX_CALLER_FUNDED_PSET_BYTES {
            return Err(Error::Protocol(
                "Funded Liquid PSET exceeds the maximum supported size".to_string(),
            ));
        }
        let pset = PartiallySignedTransaction::from_str(&funded.pset)
            .map_err(|e| Error::Protocol(format!("Invalid funded Liquid PSET: {e}")))?;
        let (tx, swap_input_index, prevouts) =
            self.validate_funded_pset(&pset, &funded.payment_output_secrets)?;
        Ok(ValidatedLiquidPset {
            tx,
            swap_input_index,
            prevouts,
        })
    }

    fn finalize_validated(
        &self,
        validated: ValidatedLiquidPset,
        keys: &Keypair,
        preimage: Option<Vec<u8>>,
    ) -> Result<Transaction, Error> {
        let ValidatedLiquidPset {
            mut tx,
            swap_input_index,
            prevouts,
        } = validated;
        let frozen_tx = tx.clone();

        let spend_script = match self.kind {
            SwapTxKind::Claim => self.swap_script.claim_script(),
            SwapTxKind::Refund => self.swap_script.refund_script(),
        };
        let leaf_hash = TapLeafHash::from_script(&spend_script, LeafVersion::default());
        let prevout_refs = prevouts.iter().collect::<Vec<_>>();
        let sighash = SighashCache::new(&tx).taproot_script_spend_signature_hash(
            swap_input_index,
            &Prevouts::All(&prevout_refs),
            leaf_hash,
            SchnorrSighashType::Default,
            self.genesis_hash,
        )?;
        let msg = Message::from_digest_slice(sighash.as_byte_array())?;
        let final_sig = SchnorrSig {
            sig: Secp256k1::new().sign_schnorr(&msg, keys),
            hash_ty: SchnorrSighashType::Default,
        };
        let control_block = self
            .swap_script
            .taproot_spendinfo()?
            .control_block(&(spend_script.clone(), LeafVersion::default()))
            .ok_or_else(|| Error::Taproot("Could not create control block".to_string()))?;
        let mut witness = Witness::new();
        witness.push(final_sig.to_vec());
        if let Some(preimage) = preimage {
            witness.push(preimage);
        }
        witness.push(spend_script.as_bytes());
        witness.push(control_block.serialize());
        tx.input[swap_input_index].witness.script_witness = witness.to_vec().into();

        let mut expected = tx.clone();
        expected.input[swap_input_index].witness =
            frozen_tx.input[swap_input_index].witness.clone();
        if expected != frozen_tx {
            return Err(Error::Protocol(
                "Liquid finalization attempted to mutate the unsigned transaction".to_string(),
            ));
        }
        let fee = tx
            .output
            .iter()
            .find(|output| output.script_pubkey.is_empty())
            .and_then(|output| output.value.explicit())
            .ok_or_else(|| {
                Error::Protocol(
                    "Swap PSET must contain one explicit policy-asset fee output".to_string(),
                )
            })?;
        let minimum_fee = tx
            .discount_vsize()
            .div_ceil(LIQUID_MIN_RELAY_FEE_DENOMINATOR) as u64;
        if fee < minimum_fee {
            return Err(Error::Protocol(format!(
                "Liquid transaction fee {fee} is below the minimum relay fee {minimum_fee}"
            )));
        }
        Ok(tx)
    }

    fn validate_funded_pset(
        &self,
        pset: &PartiallySignedTransaction,
        payment_secrets: &LiquidOutputSecrets,
    ) -> Result<(Transaction, usize, Vec<TxOut>), Error> {
        pset.sanity_check()
            .map_err(|e| Error::Protocol(format!("Invalid funded Liquid PSET: {e}")))?;
        if pset.inputs().len() > MAX_CALLER_FUNDED_INPUTS
            || pset.outputs().len() > MAX_CALLER_FUNDED_OUTPUTS
        {
            return Err(Error::Protocol(
                "Funded Liquid PSET exceeds the supported input/output limit".to_string(),
            ));
        }
        let tx = pset
            .extract_tx()
            .map_err(|e| Error::Protocol(format!("Cannot extract funded Liquid PSET: {e}")))?;
        if tx.version != 2 {
            return Err(Error::Protocol(
                "Funded Liquid PSET must use transaction version 2".to_string(),
            ));
        }
        let expected_locktime = match self.kind {
            SwapTxKind::Claim => LockTime::ZERO,
            SwapTxKind::Refund => self.swap_script.locktime,
        };
        if tx.lock_time != expected_locktime {
            return Err(Error::Protocol(
                "Funded Liquid PSET changed the swap locktime".to_string(),
            ));
        }

        let secp = Secp256k1::new();
        let mut seen = HashSet::new();
        let mut swap_input_index = None;
        let mut policy_input_total = 0u64;
        let mut prevouts = Vec::with_capacity(pset.inputs().len());
        for (index, input) in pset.inputs().iter().enumerate() {
            let outpoint = OutPoint::new(input.previous_txid, input.previous_output_index);
            if !seen.insert(outpoint) {
                return Err(Error::Protocol(
                    "Funded Liquid PSET contains duplicate inputs".to_string(),
                ));
            }
            if input.is_pegin() || input.has_issuance() {
                return Err(Error::Protocol(
                    "Liquid peg-ins and issuance are not allowed in swap PSETs".to_string(),
                ));
            }
            if input.issuance_value_rangeproof.is_some()
                || input.issuance_keys_rangeproof.is_some()
                || input.pegin_tx.is_some()
                || input.pegin_txout_proof.is_some()
                || input.pegin_genesis_hash.is_some()
                || input.pegin_claim_script.is_some()
                || input.pegin_value.is_some()
                || input.pegin_witness.is_some()
            {
                return Err(Error::Protocol(
                    "Liquid peg-in and issuance metadata is not allowed in swap PSETs".to_string(),
                ));
            }
            let witness_utxo = input.witness_utxo.clone().ok_or_else(|| {
                Error::Protocol(format!("Liquid PSET input {index} is missing witness_utxo"))
            })?;
            if let Some(non_witness_utxo) = &input.non_witness_utxo {
                if non_witness_utxo.txid() != input.previous_txid
                    || non_witness_utxo
                        .output
                        .get(input.previous_output_index as usize)
                        != Some(&witness_utxo)
                {
                    return Err(Error::Protocol(format!(
                        "Liquid PSET input {index} has inconsistent non_witness_utxo metadata"
                    )));
                }
            }
            prevouts.push(witness_utxo.clone());

            if outpoint == self.funding_outpoint {
                if swap_input_index.replace(index).is_some() {
                    return Err(Error::Protocol(
                        "Funded Liquid PSET contains the swap input more than once".to_string(),
                    ));
                }
                // The explicit asset/amount fields are present only when the
                // lockup is confidential; for an explicit one `witness_utxo`
                // already pins the asset and the amount in the clear, which is
                // the stronger check of the two.
                let confidential_lockup = !matches!(self.funding_utxo.asset, Asset::Explicit(_));
                let (expected_asset, expected_amount) = match confidential_lockup {
                    false => (None, None),
                    true => (Some(self.asset_context.swap_asset), Some(self.amount)),
                };
                if witness_utxo != self.funding_utxo
                    || input.asset != expected_asset
                    || input.amount != expected_amount
                    || input.sequence != Some(Sequence::ZERO)
                    || input
                        .final_script_sig
                        .as_ref()
                        .is_some_and(|script| !script.is_empty())
                    || input
                        .final_script_witness
                        .as_ref()
                        .is_some_and(|witness| !witness.is_empty())
                {
                    return Err(Error::Protocol(
                        "Funded Liquid PSET changed the swap input".to_string(),
                    ));
                }
                // Those explicit fields are worth only the blind proofs that
                // tie them to `witness_utxo`, and the checks above would still
                // pass on a PSET that came back without them — one no Elements
                // parser accepts. Re-verify the pair through the same check
                // the wallet's own inputs go through.
                if confidential_lockup {
                    verify_input_metadata(&secp, input, &witness_utxo, index)?;
                }
            } else {
                if input
                    .final_script_witness
                    .as_ref()
                    .is_none_or(|witness| witness.is_empty())
                {
                    return Err(Error::Protocol(format!(
                        "Liquid wallet input {index} is not finalized"
                    )));
                }
                let (asset, value) = verify_input_metadata(&secp, input, &witness_utxo, index)?;
                if asset != self.asset_context.policy_asset {
                    return Err(Error::Protocol(format!(
                        "Liquid wallet input {index} is not the policy asset"
                    )));
                }
                policy_input_total = policy_input_total.checked_add(value).ok_or_else(|| {
                    Error::Protocol("Liquid policy input amount overflow".to_string())
                })?;
            }
        }
        let swap_input_index = swap_input_index.ok_or_else(|| {
            Error::Protocol("Funded Liquid PSET is missing the swap input".to_string())
        })?;
        if policy_input_total == 0 {
            return Err(Error::LiquidFeeAssetRequired);
        }

        let mut payment_index = None;
        let mut fee = None;
        let mut policy_change_total = 0u64;
        for (index, (output, txout)) in pset.outputs().iter().zip(&tx.output).enumerate() {
            if txout.script_pubkey.is_empty() {
                if fee.is_some()
                    || !matches!(txout.asset, Asset::Explicit(asset) if asset == self.asset_context.policy_asset)
                    || !matches!(txout.value, Value::Explicit(_))
                    || !txout.nonce.is_null()
                {
                    return Err(Error::Protocol(
                        "Swap PSET must contain exactly one explicit policy-asset fee output"
                            .to_string(),
                    ));
                }
                let Value::Explicit(value) = txout.value else {
                    unreachable!()
                };
                fee = Some(value);
                continue;
            }

            if txout.script_pubkey == self.payment_script {
                if payment_index.replace(index).is_some() {
                    return Err(Error::Protocol(
                        "Funded Liquid PSET contains multiple payment outputs".to_string(),
                    ));
                }
                self.verify_payment_output(index, output, txout, payment_secrets)?;
                continue;
            }

            let (asset, value) = verify_output_metadata(&secp, output, txout, index)?;
            if asset != self.asset_context.policy_asset {
                return Err(Error::Protocol(format!(
                    "Liquid output {index} is neither the full swap payout nor policy change"
                )));
            }
            policy_change_total = policy_change_total.checked_add(value).ok_or_else(|| {
                Error::Protocol("Liquid policy change amount overflow".to_string())
            })?;
        }
        payment_index.ok_or_else(|| {
            Error::Protocol("Funded Liquid PSET is missing the full swap payout".to_string())
        })?;
        let fee = fee.ok_or_else(|| {
            Error::Protocol(
                "Swap PSET must contain exactly one explicit policy-asset fee output".to_string(),
            )
        })?;
        if fee > self.max_fee {
            return Err(Error::Protocol(format!(
                "Liquid transaction fee {fee} exceeds pinned cap {}",
                self.max_fee
            )));
        }
        let required_policy = policy_change_total
            .checked_add(fee)
            .ok_or_else(|| Error::Protocol("Liquid policy output amount overflow".to_string()))?;
        if policy_input_total < required_policy {
            return Err(Error::LiquidFeeAssetRequired);
        }
        if policy_input_total != required_policy {
            return Err(Error::Protocol(
                "Liquid policy inputs do not equal policy change plus fee".to_string(),
            ));
        }
        tx.verify_tx_amt_proofs(&secp, &prevouts)
            .map_err(|e| Error::Protocol(format!("Liquid amount proof validation failed: {e}")))?;
        Ok((tx, swap_input_index, prevouts))
    }

    fn verify_payment_output(
        &self,
        index: usize,
        output: &PsetOutput,
        txout: &TxOut,
        secrets: &LiquidOutputSecrets,
    ) -> Result<(), Error> {
        let asset = elements::AssetId::from_str(&secrets.asset_id)?;
        let abf = AssetBlindingFactor::from_str(&secrets.asset_blinding_factor)?;
        let vbf = ValueBlindingFactor::from_str(&secrets.value_blinding_factor)?;
        if asset != self.asset_context.swap_asset
            || secrets.value != self.amount
            || output.asset != Some(asset)
            || output.amount != Some(self.amount)
        {
            return Err(Error::Protocol(
                "Liquid payment output secrets do not describe the full swap payout".to_string(),
            ));
        }
        if output.blinding_key != self.payment_blinding_key {
            return Err(Error::Protocol(
                "Funded Liquid PSET changed the payment blinding key".to_string(),
            ));
        }
        let secp = Secp256k1::new();
        let expected_asset = if abf == AssetBlindingFactor::zero() {
            Asset::Explicit(asset)
        } else {
            Asset::new_confidential(&secp, asset, abf)
        };
        let expected_value =
            if vbf == ValueBlindingFactor::zero() && abf == AssetBlindingFactor::zero() {
                Value::Explicit(self.amount)
            } else {
                Value::new_confidential_from_assetid(&secp, self.amount, asset, vbf, abf)
            };
        if txout.asset != expected_asset || txout.value != expected_value {
            return Err(Error::Protocol(
                "Liquid payment output secrets do not recreate its commitments".to_string(),
            ));
        }
        match self.payment_blinding_key {
            None => {
                if abf != AssetBlindingFactor::zero()
                    || vbf != ValueBlindingFactor::zero()
                    || !matches!(txout.asset, Asset::Explicit(_))
                    || !matches!(txout.value, Value::Explicit(_))
                    || !txout.nonce.is_null()
                    || output.ecdh_pubkey.is_some()
                {
                    return Err(Error::Protocol(
                        "Explicit Liquid payment output was unexpectedly blinded".to_string(),
                    ));
                }
            }
            Some(_) => {
                if !txout.asset.is_confidential()
                    || !txout.value.is_confidential()
                    || txout.nonce.is_null()
                    || output.ecdh_pubkey.is_none()
                {
                    return Err(Error::Protocol(format!(
                        "Confidential Liquid payment output was not blinded: the payout \
                         address is confidential, so the funding wallet must blind output \
                         {index} (see LiquidPsetTemplate::payment_requires_blinding). A \
                         wallet that does not blind has to rebuild the template against \
                         the unconfidential form of the address instead"
                    )));
                }
            }
        }
        verify_output_metadata(&secp, output, txout, index)?;
        Ok(())
    }
}

/// Describe a PSET input's amount and asset to a wallet that cannot unblind it.
///
/// Named for what it does rather than for the fields it sometimes writes: on an
/// explicit prevout the honest description is *no* explicit fields at all.
///
/// `PSET_IN_EXPLICIT_VALUE`/`PSET_IN_EXPLICIT_ASSET` exist to reveal what a
/// *confidential* prevout holds, and Elements requires each of them to travel
/// with the blind proof that ties it to the commitment in `witness_utxo`. An
/// explicit prevout already states its asset and amount in the clear, there is
/// no commitment to prove anything against, and the proofs cannot be
/// constructed — so for one the fields are simply left out rather than written
/// unpaired, which no Elements parser accepts.
fn describe_input_for_wallet(
    input: &mut PsetInput,
    witness_utxo: &TxOut,
    secrets: &TxOutSecrets,
) -> Result<(), Error> {
    let (Asset::Confidential(asset_commit), Value::Confidential(value_commit)) =
        (witness_utxo.asset, witness_utxo.value)
    else {
        input.asset = None;
        input.amount = None;
        input.blind_asset_proof = None;
        input.blind_value_proof = None;
        return Ok(());
    };
    let secp = Secp256k1::new();
    input.asset = Some(secrets.asset);
    input.amount = Some(secrets.value);
    input.blind_asset_proof = Some(
        SurjectionProof::blind_asset_proof(&mut OsRng, &secp, secrets.asset, secrets.asset_bf)
            .map_err(|e| {
                Error::Protocol(format!("Cannot prove the Liquid swap input's asset: {e}"))
            })?,
    );
    input.blind_value_proof = Some(
        RangeProof::blind_value_proof(
            &mut OsRng,
            &secp,
            secrets.value,
            value_commit,
            asset_commit,
            secrets.value_bf,
        )
        .map_err(|e| {
            Error::Protocol(format!("Cannot prove the Liquid swap input's amount: {e}"))
        })?,
    );
    Ok(())
}

fn verify_input_metadata(
    secp: &Secp256k1<elements::secp256k1_zkp::All>,
    input: &PsetInput,
    witness_utxo: &TxOut,
    index: usize,
) -> Result<(elements::AssetId, u64), Error> {
    // An explicit prevout carries its own asset and amount, and cannot carry
    // the blind proofs Elements demands alongside the explicit PSET fields, so
    // a wallet legitimately omits them. Read the prevout instead, and hold any
    // fields that *are* present to it.
    if let (Asset::Explicit(committed_asset), Value::Explicit(committed_value)) =
        (witness_utxo.asset, witness_utxo.value)
    {
        if input.asset.is_some_and(|asset| asset != committed_asset)
            || input.amount.is_some_and(|value| value != committed_value)
        {
            return Err(Error::Protocol(format!(
                "Liquid PSET input {index} explicit metadata does not match witness_utxo"
            )));
        }
        return Ok((committed_asset, committed_value));
    }
    let asset = input.asset.ok_or_else(|| {
        Error::Protocol(format!(
            "Liquid PSET input {index} is missing its explicit asset"
        ))
    })?;
    let value = input.amount.ok_or_else(|| {
        Error::Protocol(format!(
            "Liquid PSET input {index} is missing its explicit amount"
        ))
    })?;
    match (witness_utxo.asset, witness_utxo.value) {
        (Asset::Confidential(asset_commit), Value::Confidential(value_commit)) => {
            let asset_proof = input.blind_asset_proof.as_ref().ok_or_else(|| {
                Error::Protocol(format!(
                    "Liquid PSET input {index} is missing blind asset proof"
                ))
            })?;
            let value_proof = input.blind_value_proof.as_ref().ok_or_else(|| {
                Error::Protocol(format!(
                    "Liquid PSET input {index} is missing blind value proof"
                ))
            })?;
            if !asset_proof.blind_asset_proof_verify(secp, asset, asset_commit)
                || !value_proof.blind_value_proof_verify(secp, value, asset_commit, value_commit)
            {
                return Err(Error::Protocol(format!(
                    "Liquid PSET input {index} blind proofs do not match witness_utxo"
                )));
            }
        }
        _ => {
            return Err(Error::Protocol(format!(
                "Liquid PSET input {index} has inconsistent or mixed commitments"
            )));
        }
    }
    Ok((asset, value))
}

fn verify_output_metadata(
    secp: &Secp256k1<elements::secp256k1_zkp::All>,
    output: &PsetOutput,
    txout: &TxOut,
    index: usize,
) -> Result<(elements::AssetId, u64), Error> {
    let asset = output.asset.ok_or_else(|| {
        Error::Protocol(format!(
            "Liquid PSET output {index} is missing its explicit asset"
        ))
    })?;
    let value = output.amount.ok_or_else(|| {
        Error::Protocol(format!(
            "Liquid PSET output {index} is missing its explicit amount"
        ))
    })?;
    match (txout.asset, txout.value) {
        (Asset::Explicit(committed_asset), Value::Explicit(committed_value))
            if committed_asset == asset && committed_value == value => {}
        (Asset::Confidential(asset_commit), Value::Confidential(value_commit)) => {
            let asset_proof = output.blind_asset_proof.as_ref().ok_or_else(|| {
                Error::Protocol(format!(
                    "Liquid PSET output {index} is missing blind asset proof"
                ))
            })?;
            let value_proof = output.blind_value_proof.as_ref().ok_or_else(|| {
                Error::Protocol(format!(
                    "Liquid PSET output {index} is missing blind value proof"
                ))
            })?;
            if !asset_proof.blind_asset_proof_verify(secp, asset, asset_commit)
                || !value_proof.blind_value_proof_verify(secp, value, asset_commit, value_commit)
            {
                return Err(Error::Protocol(format!(
                    "Liquid PSET output {index} blind proofs do not match commitments"
                )));
            }
        }
        _ => {
            return Err(Error::Protocol(format!(
                "Liquid PSET output {index} has inconsistent or mixed commitments"
            )));
        }
    }
    Ok((asset, value))
}

/// Liquid swap transaction helper.
#[derive(Debug, Clone)]
pub struct LiquidSwapTx {
    pub kind: SwapTxKind,
    pub swap_script: LiquidSwapScript,
    pub output_address: Address,
    /// Extra fixed-amount outputs paid in addition to `output_address`.
    /// `output_address` receives the remainder (input - fee - sum of these)
    /// and remains the first payment output.
    pub additional_outputs: Vec<(Address, u64)>,
    pub funding_outpoint: OutPoint,
    pub funding_utxo: TxOut, // there should only ever be one outpoint in a swap
    pub genesis_hash: BlockHash, // Required to calculate sighash
}

/// Deprecated compatibility alias. Use [`LiquidSwapTx`].
#[deprecated(since = "0.4.2", note = "renamed to LiquidSwapTx")]
pub type LBtcSwapTx = LiquidSwapTx;

impl LiquidSwapTx {
    /// Craft a new ClaimTx from a caller-provided lockup UTXO, without any Boltz
    /// API access. Only works for Reverse and Chain Swaps.
    ///
    /// The UTXO goes through the same checks as [`Self::new_claim`]: it must
    /// pay this swap's script in the swap asset with exactly the expected
    /// amount, or construction fails. [`LiquidSwapScript::fetch_utxo`] returns
    /// a UTXO that passes them.
    pub async fn new_claim_with_utxo<LC: LiquidClient + ?Sized>(
        swap_script: LiquidSwapScript,
        output_address: String,
        liquid_client: &LC,
        utxo: (OutPoint, TxOut),
    ) -> Result<LiquidSwapTx, Error> {
        if swap_script.requires_caller_funded_pset() {
            return Err(Error::Protocol(
                "L-USDT claims require the caller-funded PSET flow".to_string(),
            ));
        }
        if swap_script.swap_type == SwapType::Submarine {
            return Err(Error::Protocol(
                "Claim transactions cannot be constructed for Submarine swaps.".to_string(),
            ));
        }

        let network = liquid_client.network();
        let output_address = parse_output_address(&output_address, network)?;
        let utxo = swap_script
            .select_utxo([utxo], network, None, SwapTxKind::Claim)?
            .ok_or(Error::Protocol(
                "Provided UTXO does not pay this swap's script".to_string(),
            ))?;
        let genesis_hash = liquid_client.get_genesis_hash().await?;

        Ok(LiquidSwapTx {
            kind: SwapTxKind::Claim,
            swap_script,
            output_address,
            additional_outputs: Vec::new(),
            funding_outpoint: utxo.0,
            funding_utxo: utxo.1,
            genesis_hash,
        })
    }

    /// Add fixed-amount outputs (in satoshis) paid in addition to the primary
    /// output address. The primary output receives the remainder
    /// (input - fee - sum of additional outputs) and remains the first payment
    /// output, with the additional outputs following in the given order:
    /// claims order outputs [primary, additions.., fee], refunds
    /// [fee, primary, additions..].
    ///
    /// Calling this again replaces the previously set list. Amounts must be
    /// positive, and the additional outputs must match the primary output's
    /// encoding: confidential for a blinded spend, explicit for an explicit
    /// one. Violations error when the transaction is built. Cooperative
    /// signing commits to every output, including the additional ones.
    pub fn with_additional_outputs(mut self, additional_outputs: Vec<(Address, u64)>) -> Self {
        self.additional_outputs = additional_outputs;
        self
    }

    /// Craft a new ClaimTx. Only works for Reverse and Chain Swaps.
    pub async fn new_claim<LC: LiquidClient + ?Sized>(
        swap_script: LiquidSwapScript,
        output_address: String,
        liquid_client: &LC,
        kaleidoswap: &BoltzApiClientV2,
        swap_id: String,
    ) -> Result<LiquidSwapTx, Error> {
        if swap_script.requires_caller_funded_pset() {
            return Err(Error::Protocol(
                "L-USDT claims require the caller-funded PSET flow".to_string(),
            ));
        }
        let utxo = swap_script
            .fetch_swap_utxo(
                None,
                liquid_client,
                kaleidoswap,
                &swap_id,
                SwapTxKind::Claim,
            )
            .await?;

        Self::new_claim_with_utxo(swap_script, output_address, liquid_client, utxo).await
    }

    /// Construct a RefundTX corresponding to the swap_script. Only works for Submarine and Chain Swaps.
    pub async fn new_refund<LC: LiquidClient + ?Sized>(
        swap_script: LiquidSwapScript,
        output_address: &str,
        liquid_client: &LC,
        kaleidoswap: &BoltzApiClientV2,
        swap_id: String,
    ) -> Result<LiquidSwapTx, Error> {
        if swap_script.requires_caller_funded_pset() {
            return Err(Error::Protocol(
                "L-USDT refunds require the caller-funded PSET flow".to_string(),
            ));
        }
        if swap_script.swap_type == SwapType::ReverseSubmarine {
            return Err(Error::Protocol(
                "Refund Txs cannot be constructed for Reverse Submarine Swaps.".to_string(),
            ));
        }

        let address = parse_output_address(output_address, liquid_client.network())?;
        let (funding_outpoint, funding_utxo) = swap_script
            .fetch_swap_utxo(
                None,
                liquid_client,
                kaleidoswap,
                &swap_id,
                SwapTxKind::Refund,
            )
            .await?;

        let genesis_hash = liquid_client.get_genesis_hash().await?;

        Ok(LiquidSwapTx {
            kind: SwapTxKind::Refund,
            swap_script,
            output_address: address,
            additional_outputs: Vec::new(),
            funding_outpoint,
            funding_utxo,
            genesis_hash,
        })
    }

    /// Construct a RefundTx from a caller-provided lockup UTXO, without any Boltz
    /// API access. Only works for Submarine and Chain Swaps.
    ///
    /// The UTXO goes through the same checks as [`Self::new_refund`]: it must
    /// pay this swap's script in the swap asset with a positive amount, or
    /// construction fails.
    pub async fn new_refund_with_utxo<LC: LiquidClient + ?Sized>(
        swap_script: LiquidSwapScript,
        output_address: &str,
        liquid_client: &LC,
        utxo: (OutPoint, TxOut),
    ) -> Result<LiquidSwapTx, Error> {
        if swap_script.requires_caller_funded_pset() {
            return Err(Error::Protocol(
                "L-USDT refunds require the caller-funded PSET flow".to_string(),
            ));
        }
        if swap_script.swap_type == SwapType::ReverseSubmarine {
            return Err(Error::Protocol(
                "Refund Txs cannot be constructed for Reverse Submarine Swaps.".to_string(),
            ));
        }

        let network = liquid_client.network();
        let address = parse_output_address(output_address, network)?;
        let utxo = swap_script
            .select_utxo([utxo], network, None, SwapTxKind::Refund)?
            .ok_or(Error::Protocol(
                "Provided UTXO does not pay this swap's script".to_string(),
            ))?;
        let genesis_hash = liquid_client.get_genesis_hash().await?;

        Ok(LiquidSwapTx {
            kind: SwapTxKind::Refund,
            swap_script,
            output_address: address,
            additional_outputs: Vec::new(),
            funding_outpoint: utxo.0,
            funding_utxo: utxo.1,
            genesis_hash,
        })
    }

    /// Compute the Musig partial signature.
    /// This is used to cooperatively close a Submarine or Chain Swap.
    pub fn partial_sign(
        &self,
        keys: &Keypair,
        pub_nonce: &str,
        transaction_hash: &str,
    ) -> Result<(musig::PartialSignature, musig::PublicNonce), Error> {
        if self.swap_script.requires_caller_funded_pset() {
            return Err(Error::Protocol(
                "Cooperative Liquid signing is disabled for L-USDT".to_string(),
            ));
        }
        self.swap_script
            .partial_sign(keys, pub_nonce, transaction_hash)
    }

    /// Sign a claim transaction.
    /// Panics if called on a Submarine Swap or Refund Tx.
    /// If the claim is cooperative, provide the other party's partial sigs.
    /// If this is None, transaction will be claimed via taproot script path.
    pub async fn sign_claim(
        &self,
        keys: &Keypair,
        preimage: &Preimage,
        fee: Fee,
        is_cooperative: Option<Cooperative<'_>>,
        is_discount_ct: bool,
    ) -> Result<Transaction, Error> {
        self.sign_claim_with(
            &KeypairSigner::new(*keys),
            preimage,
            fee,
            is_cooperative,
            is_discount_ct,
        )
        .await
    }

    /// [`Self::sign_claim`] with the swap key behind a [`SpendSigner`].
    pub async fn sign_claim_with(
        &self,
        signer: &dyn SpendSigner,
        preimage: &Preimage,
        fee: Fee,
        is_cooperative: Option<Cooperative<'_>>,
        is_discount_ct: bool,
    ) -> Result<Transaction, Error> {
        if self.swap_script.requires_caller_funded_pset() {
            return Err(Error::Protocol(
                "L-USDT claims require the caller-funded PSET flow".to_string(),
            ));
        }
        if self.swap_script.swap_type == SwapType::Submarine {
            return Err(Error::Protocol(
                "Claim Tx signing is not applicable for Submarine Swaps".to_string(),
            ));
        }

        if self.kind == SwapTxKind::Refund {
            return Err(Error::Protocol(
                "Cannot sign claim with refund-type LiquidSwapTx".to_string(),
            ));
        }

        let preimage_bytes = preimage
            .bytes
            .ok_or(Error::Protocol("No preimage provided".to_string()))?;
        let actual_hashlock = hash160::Hash::hash(&preimage_bytes);
        if actual_hashlock != self.swap_script.hashlock {
            return Err(Error::Protocol(format!(
                "Preimage hashlock mismatch: {},{}",
                actual_hashlock, self.swap_script.hashlock
            )));
        }

        let mut claim_tx = create_tx_with_fee(
            fee,
            |fee| self.create_claim(preimage, fee, is_cooperative.is_some()),
            |tx| tx_size(&tx, is_discount_ct),
        )?;

        // If its a cooperative claim, compute the Musig2 Aggregate Signature and use Keypath spending
        if is_cooperative.is_none() {
            let claim_script = self.swap_script.claim_script();
            claim_tx.input[0].witness = self
                .script_path_witness(&claim_tx, &claim_script, signer)
                .await?;
            return Ok(claim_tx);
        }

        if let Some(Cooperative {
            boltz_api,
            swap_id,
            signature,
            ..
        }) = is_cooperative
        {
            let claim_tx_taproot_hash = SighashCache::new(&claim_tx)
                .taproot_key_spend_signature_hash(
                    0,
                    &Prevouts::All(&[&self.funding_utxo]),
                    SchnorrSighashType::Default,
                    self.genesis_hash,
                )?;

            let msg = *claim_tx_taproot_hash.as_byte_array();
            let session = self.swap_script.musig_session(msg)?;
            let claim_pub_nonce = signer.musig_nonce(&session).await?;

            // Step 7: Get boltz's partial sig
            let claim_tx_hex = serialize(&claim_tx).to_lower_hex_string();
            let partial_sig_resp = match self.swap_script.swap_type {
                SwapType::Chain => {
                    boltz_api
                        .post_chain_claim_tx_details(
                            &swap_id,
                            preimage,
                            signature,
                            ToSign {
                                pub_nonce: claim_pub_nonce.serialize().to_lower_hex_string(),
                                transaction: claim_tx_hex,
                                index: 0,
                            },
                        )
                        .await
                }
                SwapType::ReverseSubmarine => {
                    boltz_api
                        .get_reverse_partial_sig(
                            &swap_id,
                            preimage,
                            &claim_pub_nonce,
                            &claim_tx_hex,
                        )
                        .await
                }
                _ => Err(Error::Protocol(format!(
                    "Cannot get partial sig for {:?} Swap",
                    self.swap_script.swap_type
                ))),
            }?;

            let boltz_public_nonce = musig::PublicNonce::from_str(&partial_sig_resp.pub_nonce)?;

            let boltz_partial_sig =
                musig::PartialSignature::from_str(&partial_sig_resp.partial_signature)?;

            let schnorr_sig = finish_musig(
                signer,
                &session,
                &claim_pub_nonce,
                &boltz_public_nonce,
                &boltz_partial_sig,
                self.swap_script.sender_pubkey.inner,
            )
            .await?;

            let final_schnorr_sig = SchnorrSig {
                sig: convert_schnorr_signature(schnorr_sig),
                hash_ty: SchnorrSighashType::Default,
            };

            let output_key = self.swap_script.taproot_spendinfo()?.output_key();

            let secp = Secp256k1::new();
            let msg = Message::from_digest_slice(&msg)?;
            secp.verify_schnorr(&final_schnorr_sig.sig, &msg, &output_key.into_inner())?;

            let mut script_witness = Witness::new();
            script_witness.push(final_schnorr_sig.to_vec());

            let witness = TxInWitness {
                amount_rangeproof: elements::RangeProof::EMPTY,
                inflation_keys_rangeproof: elements::RangeProof::EMPTY,
                script_witness: script_witness.to_vec().into(),
                pegin_witness: elements::PeginWitness::EMPTY,
            };

            claim_tx.input[0].witness = witness;
        }

        Ok(claim_tx)
    }

    /// Build the payout and fee outputs for a legacy single-input Liquid spend.
    ///
    /// The HTLC may be confidential with its blinding key or fully explicit;
    /// KaleidoSwap Maker creates explicit L-BTC HTLCs. The destination address
    /// may likewise be confidential or explicit. The one unsupported pairing is
    /// a confidential HTLC swept to an explicit destination: the input's
    /// blinding factors would have no blinded output to balance against, so the
    /// Pedersen commitments could not sum to zero.
    ///
    /// The primary output, which receives the remainder, comes first, then any
    /// additional fixed-amount outputs. In a blinded spend the last payment
    /// output balances the blinding against the input and the fee output.
    fn build_payout_outputs(
        &self,
        secp: &Secp256k1<elements::secp256k1_zkp::All>,
        rng: &mut OsRng,
        absolute_fees: u64,
    ) -> Result<(Vec<TxOut>, TxOut), Error> {
        let blinding_pubkey = self.output_address.blinding_pubkey;
        if blinding_pubkey.is_none() && self.swap_script.blinding_key.is_some() {
            return Err(Error::Protocol(
                "Confidential Liquid HTLC requires a confidential destination address".to_string(),
            ));
        }

        let funding_secrets =
            unblind_swap_output(&self.funding_utxo, self.swap_script.blinding_secret())?;
        let asset_id = funding_secrets.asset;

        let total_additional =
            self.additional_outputs
                .iter()
                .try_fold(0u64, |sum, (_, amount)| {
                    if *amount == 0 {
                        return Err(Error::Protocol(
                            "Additional output amount must be greater than zero.".to_string(),
                        ));
                    }
                    sum.checked_add(*amount).ok_or(Error::Protocol(
                        "Additional output amounts overflow.".to_string(),
                    ))
                })?;
        let primary_value = Amount::from_sat(funding_secrets.value)
            .checked_sub(Amount::from_sat(absolute_fees))
            .and_then(|value| value.checked_sub(Amount::from_sat(total_additional)))
            .ok_or(Error::Protocol(format!(
                "Output value {} is less than fees {} plus additional outputs {}",
                funding_secrets.value, absolute_fees, total_additional
            )))?;
        let fee_output = TxOut::new_fee(absolute_fees, asset_id);
        let destinations: Vec<(&Address, u64)> =
            std::iter::once((&self.output_address, primary_value.to_sat()))
                .chain(self.additional_outputs.iter().map(|(a, v)| (a, *v)))
                .collect();

        // A zero-value primary cannot be relayed, and in a blinded spend the
        // rangeproof cannot prove it either.
        if primary_value == Amount::ZERO {
            return Err(Error::Protocol(
                "Primary output value is zero after fees and additional outputs".to_string(),
            ));
        }

        if blinding_pubkey.is_none() {
            // Explicit HTLC to an explicit destination: every blinding factor in
            // the transaction is zero, so the outputs carry no proofs.
            if destinations
                .iter()
                .any(|(address, _)| address.blinding_pubkey.is_some())
            {
                return Err(Error::Protocol(
                    "Additional outputs of an explicit Liquid spend must be explicit".to_string(),
                ));
            }
            for (address, value) in &destinations {
                let dust = bitcoin::Script::from_bytes(address.script_pubkey().as_bytes())
                    .minimal_non_dust()
                    .to_sat();
                if *value < dust {
                    return Err(Error::Protocol(format!(
                        "Explicit output of {value} sat to {address} is below the {dust} sat dust threshold"
                    )));
                }
            }
            let payment_outputs = destinations
                .iter()
                .map(|(address, value)| TxOut {
                    script_pubkey: address.script_pubkey(),
                    value: Value::Explicit(*value),
                    asset: Asset::Explicit(asset_id),
                    nonce: elements::confidential::Nonce::Null,
                    witness: TxOutWitness::default(),
                })
                .collect();
            return Ok((payment_outputs, fee_output));
        }

        let input_blinding_factors = [(
            funding_secrets.value,
            funding_secrets.asset_bf,
            funding_secrets.value_bf,
        )];
        let mut output_blinding_factors: Vec<(u64, AssetBlindingFactor, ValueBlindingFactor)> =
            vec![(
                absolute_fees,
                AssetBlindingFactor::zero(),
                ValueBlindingFactor::zero(),
            )];
        let last_index = destinations.len() - 1;
        let mut payment_outputs = Vec::with_capacity(destinations.len());

        for (i, (address, value)) in destinations.into_iter().enumerate() {
            let blinding_pubkey = address.blinding_pubkey.ok_or(Error::Protocol(
                "Additional outputs of a confidential Liquid spend must be confidential"
                    .to_string(),
            ))?;
            let script_pubkey = address.script_pubkey();
            let out_abf = AssetBlindingFactor::new(&mut *rng);
            let (blinded_asset, asset_surjection_proof) =
                Asset::Explicit(asset_id).blind(&mut *rng, secp, out_abf, &[funding_secrets])?;

            let out_vbf = if i == last_index {
                ValueBlindingFactor::last(
                    secp,
                    value,
                    out_abf,
                    &input_blinding_factors,
                    &output_blinding_factors,
                )
            } else {
                ValueBlindingFactor::new(&mut *rng)
            };
            let (blinded_value, nonce, rangeproof) = Value::Explicit(value).blind(
                secp,
                out_vbf,
                blinding_pubkey,
                SecretKey::new(&mut *rng),
                &script_pubkey,
                &elements::RangeProofMessage::new(asset_id, out_abf),
            )?;
            if i != last_index {
                output_blinding_factors.push((value, out_abf, out_vbf));
            }

            payment_outputs.push(TxOut {
                script_pubkey,
                value: blinded_value,
                asset: blinded_asset,
                nonce,
                witness: TxOutWitness {
                    surjection_proof: asset_surjection_proof, // from asset blinding
                    rangeproof,                               // from value blinding
                },
            });
        }

        Ok((payment_outputs, fee_output))
    }

    fn create_claim(
        &self,
        preimage: &Preimage,
        absolute_fees: u64,
        is_cooperative: bool,
    ) -> Result<Transaction, Error> {
        if preimage.bytes.is_none() {
            return Err(Error::Protocol("No preimage provided".to_string()));
        }

        let claim_txin = TxIn {
            sequence: Sequence::MAX,
            previous_output: self.funding_outpoint,
            script_sig: Script::new(),
            witness: TxInWitness::default(),
            is_pegin: false,
            asset_issuance: AssetIssuance::default(),
        };

        let secp = Secp256k1::new();
        let mut rng = OsRng;

        let (mut output, fee_output) = self.build_payout_outputs(&secp, &mut rng, absolute_fees)?;
        output.push(fee_output);

        let mut claim_tx = Transaction {
            version: 2,
            lock_time: LockTime::ZERO,
            input: vec![claim_txin],
            output,
        };

        if is_cooperative {
            claim_tx.input[0].witness = Self::stubbed_cooperative_witness();
        } else {
            // Script path. The signature is a placeholder of the same size,
            // replaced once the transaction is final.
            claim_tx.input[0].sequence = Sequence::ZERO;
            let claim_script = self.swap_script.claim_script();

            let control_block = match self
                .swap_script
                .taproot_spendinfo()?
                .control_block(&(claim_script.clone(), LeafVersion::default()))
            {
                Some(r) => r,
                None => return Err(Error::Taproot("Could not create control block".to_string())),
            };

            let mut script_witness = Witness::new();
            script_witness.push(STUB_SIGNATURE);
            script_witness.push(preimage.bytes.ok_or(Error::Protocol(
                "Preimage bytes not available - cannot claim without actual preimage".to_string(),
            ))?);
            script_witness.push(claim_script.as_bytes());
            script_witness.push(control_block.serialize());

            let witness = TxInWitness {
                amount_rangeproof: elements::RangeProof::EMPTY,
                inflation_keys_rangeproof: elements::RangeProof::EMPTY,
                script_witness: script_witness.to_vec().into(),
                pegin_witness: elements::PeginWitness::EMPTY,
            };

            claim_tx.input[0].witness = witness;
        }

        Ok(claim_tx)
    }

    /// Sign a refund transaction.
    /// Panics if called on a Reverse Swap or Claim Tx.
    pub async fn sign_refund(
        &self,
        keys: &Keypair,
        fee: Fee,
        is_cooperative: Option<Cooperative<'_>>,
        is_discount_ct: bool,
    ) -> Result<Transaction, Error> {
        self.sign_refund_with(
            &KeypairSigner::new(*keys),
            fee,
            is_cooperative,
            is_discount_ct,
        )
        .await
    }

    /// [`Self::sign_refund`] with the swap key behind a [`SpendSigner`].
    pub async fn sign_refund_with(
        &self,
        signer: &dyn SpendSigner,
        fee: Fee,
        is_cooperative: Option<Cooperative<'_>>,
        is_discount_ct: bool,
    ) -> Result<Transaction, Error> {
        if self.swap_script.requires_caller_funded_pset() {
            return Err(Error::Protocol(
                "L-USDT refunds require the caller-funded PSET flow".to_string(),
            ));
        }
        if self.swap_script.swap_type == SwapType::ReverseSubmarine {
            return Err(Error::Protocol(
                "Refund Tx signing is not applicable for Reverse Submarine Swaps".to_string(),
            ));
        }

        if self.kind == SwapTxKind::Claim {
            return Err(Error::Protocol(
                "Cannot sign refund with a claim-type LiquidSwapTx".to_string(),
            ));
        }

        let mut refund_tx = create_tx_with_fee(
            fee,
            |fee| self.create_refund(fee, is_cooperative.is_some()),
            |tx| tx_size(&tx, is_discount_ct),
        )?;

        if is_cooperative.is_none() {
            let refund_script = self.swap_script.refund_script();
            refund_tx.input[0].witness = self
                .script_path_witness(&refund_tx, &refund_script, signer)
                .await?;
            return Ok(refund_tx);
        }

        if let Some(Cooperative {
            boltz_api,
            swap_id,
            swap_auth,
            ..
        }) = is_cooperative
        {
            let secp = Secp256k1::new();

            refund_tx.lock_time = LockTime::ZERO;

            let claim_tx_taproot_hash = SighashCache::new(&refund_tx)
                .taproot_key_spend_signature_hash(
                    0,
                    &Prevouts::All(&[&self.funding_utxo]),
                    SchnorrSighashType::Default,
                    self.genesis_hash,
                )?;

            let msg = *claim_tx_taproot_hash.as_byte_array();
            let session = self.swap_script.musig_session(msg)?;
            let pub_nonce = signer.musig_nonce(&session).await?;

            // Step 7: Get boltz's partial sig
            let refund_tx_hex = serialize(&refund_tx).to_lower_hex_string();
            let partial_sig_resp = match self.swap_script.swap_type {
                SwapType::Chain => {
                    boltz_api
                        .get_chain_partial_sig_with_swap_auth(
                            &swap_id,
                            0,
                            &pub_nonce,
                            &refund_tx_hex,
                            swap_auth.as_deref(),
                        )
                        .await
                }
                SwapType::Submarine => {
                    boltz_api
                        .get_submarine_partial_sig_with_swap_auth(
                            &swap_id,
                            0,
                            &pub_nonce,
                            &refund_tx_hex,
                            swap_auth.as_deref(),
                        )
                        .await
                }
                _ => Err(Error::Protocol(format!(
                    "Cannot get partial sig for {:?} Swap",
                    self.swap_script.swap_type
                ))),
            }?;

            let boltz_public_nonce = musig::PublicNonce::from_str(&partial_sig_resp.pub_nonce)?;

            let boltz_partial_sig =
                musig::PartialSignature::from_str(&partial_sig_resp.partial_signature)?;

            let schnorr_sig = finish_musig(
                signer,
                &session,
                &pub_nonce,
                &boltz_public_nonce,
                &boltz_partial_sig,
                self.swap_script.receiver_pubkey.inner,
            )
            .await?;

            let final_schnorr_sig = SchnorrSig {
                sig: convert_schnorr_signature(schnorr_sig),
                hash_ty: SchnorrSighashType::Default,
            };

            let output_key = self.swap_script.taproot_spendinfo()?.output_key();

            let msg = Message::from_digest_slice(&msg)?;
            secp.verify_schnorr(&final_schnorr_sig.sig, &msg, &output_key.into_inner())?;

            let mut script_witness = Witness::new();
            script_witness.push(final_schnorr_sig.to_vec());

            let witness = TxInWitness {
                amount_rangeproof: elements::RangeProof::EMPTY,
                inflation_keys_rangeproof: elements::RangeProof::EMPTY,
                script_witness: script_witness.to_vec().into(),
                pegin_witness: elements::PeginWitness::EMPTY,
            };

            refund_tx.input[0].witness = witness;
        }

        Ok(refund_tx)
    }

    fn create_refund(
        &self,
        absolute_fees: u64,
        is_cooperative: bool,
    ) -> Result<Transaction, Error> {
        // Create unsigned refund transaction
        let refund_txin = TxIn {
            sequence: Sequence::MAX,
            previous_output: self.funding_outpoint,
            script_sig: Script::new(),
            witness: TxInWitness::default(),
            is_pegin: false,
            asset_issuance: AssetIssuance::default(),
        };

        let secp = Secp256k1::new();
        let mut rng = OsRng;

        let (payment_outputs, fee_output) =
            self.build_payout_outputs(&secp, &mut rng, absolute_fees)?;
        let mut output = vec![fee_output];
        output.extend(payment_outputs);

        let refund_script = self.swap_script.refund_script();

        let mut refund_tx = Transaction {
            version: 2,
            lock_time: self.swap_script.locktime,
            input: vec![refund_txin],
            output,
        };

        if is_cooperative {
            refund_tx.input[0].witness = Self::stubbed_cooperative_witness();
        } else {
            // The signature is a placeholder of the same size, replaced once
            // the transaction is final.
            refund_tx.input[0].sequence = Sequence::ZERO;

            let control_block = match self
                .swap_script
                .taproot_spendinfo()?
                .control_block(&(refund_script.clone(), LeafVersion::default()))
            {
                Some(r) => r,
                None => return Err(Error::Taproot("Could not create control block".to_string())),
            };

            let mut script_witness = Witness::new();
            script_witness.push(STUB_SIGNATURE);
            script_witness.push(refund_script.as_bytes());
            script_witness.push(control_block.serialize());

            let witness = TxInWitness {
                amount_rangeproof: elements::RangeProof::EMPTY,
                inflation_keys_rangeproof: elements::RangeProof::EMPTY,
                script_witness: script_witness.to_vec().into(),
                pegin_witness: elements::PeginWitness::EMPTY,
            };

            refund_tx.input[0].witness = witness;
        }

        Ok(refund_tx)
    }

    /// The script-path witness of `tx`'s only input, its placeholder
    /// signature replaced with one from `signer`.
    async fn script_path_witness(
        &self,
        tx: &Transaction,
        leaf_script: &Script,
        signer: &dyn SpendSigner,
    ) -> Result<TxInWitness, Error> {
        let leaf_hash = TapLeafHash::from_script(leaf_script, LeafVersion::default());
        let sighash = SighashCache::new(tx).taproot_script_spend_signature_hash(
            0,
            &Prevouts::All(&[&self.funding_utxo]),
            leaf_hash,
            SchnorrSighashType::Default,
            self.genesis_hash,
        )?;
        let sig = script_path_signature(signer, *sighash.as_byte_array()).await?;
        let final_sig = SchnorrSig {
            sig,
            hash_ty: SchnorrSighashType::Default,
        };
        let mut witness = tx.input[0].witness.clone();
        let mut script_witness = witness.script_witness.to_vec();
        script_witness[0] = final_sig.to_vec();
        witness.script_witness = script_witness.into();
        Ok(witness)
    }

    fn stubbed_cooperative_witness() -> TxInWitness {
        let mut witness = Witness::new();
        // Stub because we don't want to create cooperative signatures here
        // but still be able to have an accurate size estimation
        witness.push(STUB_SIGNATURE);

        TxInWitness {
            amount_rangeproof: elements::RangeProof::EMPTY,
            inflation_keys_rangeproof: elements::RangeProof::EMPTY,
            script_witness: witness.to_vec().into(),
            pegin_witness: elements::PeginWitness::EMPTY,
        }
    }

    /// Calculate the size of a transaction.
    /// Use this before calling drain to help calculate the absolute fees.
    /// Multiply the size by the fee_rate to get the absolute fees.
    pub fn size(
        &self,
        _keys: &Keypair,
        is_cooperative: bool,
        is_discount_ct: bool,
    ) -> Result<usize, Error> {
        let dummy_abs_fee = 1;
        let tx = match self.kind {
            SwapTxKind::Claim => {
                let preimage = Preimage::from_vec([0; 32].to_vec())?;
                self.create_claim(&preimage, dummy_abs_fee, is_cooperative)?
            }
            SwapTxKind::Refund => self.create_refund(dummy_abs_fee, is_cooperative)?,
        };
        Ok(tx_size(&tx, is_discount_ct))
    }

    /// Broadcast transaction to the network
    pub async fn broadcast<LC: LiquidClient + ?Sized>(
        &self,
        signed_tx: &Transaction,
        liquid_client: &LC,
    ) -> Result<String, Error> {
        liquid_client.broadcast_tx(signed_tx).await
    }
}

fn convert_schnorr_signature(
    schnorr_sig: secp256k1_musig::schnorr::Signature,
) -> bitcoin::secp256k1::schnorr::Signature {
    bitcoin::secp256k1::schnorr::Signature::from_slice(schnorr_sig.as_byte_array())
        .expect("signature size matches")
}

fn convert_pubkeys_for_musig(
    pubkeys: &[elements::secp256k1_zkp::PublicKey; 2],
) -> [secp256k1_musig::PublicKey; 2] {
    [
        convert_public_key(pubkeys[0]),
        convert_public_key(pubkeys[1]),
    ]
}

fn convert_xonly_key(key: secp256k1_musig::XOnlyPublicKey) -> bitcoin::XOnlyPublicKey {
    bitcoin::XOnlyPublicKey::from_slice(&key.to_byte_array()[..]).expect("xonly key size matches")
}

fn convert_public_key(key: elements::secp256k1_zkp::PublicKey) -> secp256k1_musig::PublicKey {
    secp256k1_musig::PublicKey::from_slice(&key.serialize()[..]).expect("public key size matches")
}

impl SwapScriptCommon for LiquidSwapScript {
    fn swap_type(&self) -> SwapType {
        self.swap_type
    }

    fn receiver_pubkey(&self) -> PublicKey {
        self.receiver_pubkey
    }

    fn hashlock(&self) -> hash160::Hash {
        self.hashlock
    }

    /// Compute the Musig partial signature.
    /// This is used to cooperatively close a Submarine or Chain Swap.
    fn partial_sign(
        &self,
        keys: &Keypair,
        pub_nonce: &str,
        transaction_hash: &str,
    ) -> Result<(musig::PartialSignature, musig::PublicNonce), Error> {
        if self.requires_caller_funded_pset() {
            return Err(Error::Protocol(
                "Cooperative Liquid signing is disabled for L-USDT".to_string(),
            ));
        }

        // Step 1: Start with a Musig KeyAgg Cache
        let pubkeys = [self.receiver_pubkey.inner, self.sender_pubkey.inner];
        let [a, b] = convert_pubkeys_for_musig(&pubkeys);

        let mut key_agg_cache = musig::KeyAggCache::new(&[&a, &b]);

        let tweak = Scalar::from_be_bytes(*self.taproot_spendinfo()?.tap_tweak().as_byte_array())?;

        let _ = key_agg_cache.pubkey_xonly_tweak_add(&tweak)?;

        let msg = hex_to_bytes32(transaction_hash)?;

        // Step 4: Start the Musig2 Signing session
        let mut extra_rand = [0u8; 32];
        OsRng.fill_bytes(&mut extra_rand);

        let musig_keys = convert_keypair(keys);
        let (gen_sec_nonce, gen_pub_nonce) = musig::new_nonce_pair(
            musig::SessionSecretRand::assume_uniformly_random(rng_32b()),
            Some(&key_agg_cache),
            Some(musig_keys.secret_key()),
            convert_public_key(keys.public_key()),
            Some(&msg),
            Some(extra_rand),
        );

        let boltz_nonce = musig::PublicNonce::from_str(pub_nonce)?;

        let agg_nonce = musig::AggregatedNonce::new(&[&boltz_nonce, &gen_pub_nonce]);

        let musig_session = musig::Session::new(&key_agg_cache, agg_nonce, &msg);

        let partial_sig =
            musig_session.partial_sign(gen_sec_nonce, &convert_keypair(keys), &key_agg_cache);

        Ok((partial_sig, gen_pub_nonce))
    }
}

fn convert_keypair(keys: &Keypair) -> secp256k1_musig::Keypair {
    secp256k1_musig::Keypair::from_secret_bytes(keys.secret_bytes()).expect("keypair size matches")
}

/// Liquid's minimum relay fee rate, in sat per 1000 vbytes.
const LIQUID_MIN_RELAY_FEE_SAT_PER_KVB: u64 = 100;

/// A claim of a non-L-BTC Liquid lockup (L-USDT) that pays its network fee
/// from the L-BTC claim-fee output the maker's lockup carries beside the
/// asset, so the claiming wallet needs no L-BTC.
///
/// The maker adds that output when the create request sets
/// `claimFeeOutput`; the response's `claimFeeOutput.amount` (top level on a
/// reverse swap, under `claimDetails` on a chain swap) is the value to pass
/// to [`Self::new`]. The claim spends both HTLC outputs by script path,
/// pays the full asset amount to the payout address and the whole L-BTC
/// output as the fee. Explicit (unblinded) lockups only, as the KaleidoSwap
/// maker mints them.
#[derive(Debug, Clone)]
pub struct LiquidFeeOutputClaim {
    swap_script: LiquidSwapScript,
    output_address: Address,
    asset_input: (OutPoint, TxOut),
    fee_input: (OutPoint, TxOut),
    genesis_hash: BlockHash,
}

impl LiquidFeeOutputClaim {
    /// Find the asset and fee outputs of `lockup_tx` for `swap_script`.
    ///
    /// The asset output must pay the swap script in the swap asset with the
    /// exact expected amount, as for every claim. The fee output must pay the
    /// same script, explicitly, `fee_output_sat` of the policy asset.
    pub fn new(
        swap_script: LiquidSwapScript,
        output_address: &str,
        network: LiquidChain,
        lockup_tx: &Transaction,
        fee_output_sat: u64,
        genesis_hash: BlockHash,
    ) -> Result<Self, Error> {
        if !swap_script.requires_caller_funded_pset() {
            return Err(Error::Protocol(
                "A claim-fee output claim is only for non-L-BTC Liquid lockups".to_string(),
            ));
        }
        if swap_script.swap_type == SwapType::Submarine {
            return Err(Error::Protocol(
                "Claim transactions cannot be constructed for Submarine swaps.".to_string(),
            ));
        }
        if swap_script.blinding_key.is_some() {
            return Err(Error::Protocol(
                "A claim-fee output claim needs an explicit (unblinded) lockup".to_string(),
            ));
        }
        if fee_output_sat == 0 {
            return Err(Error::Protocol(
                "The claim-fee output must be greater than zero".to_string(),
            ));
        }
        let output_address = parse_output_address(output_address, network)?;
        let txid = lockup_tx.txid();
        let outputs = || {
            lockup_tx
                .output
                .iter()
                .cloned()
                .enumerate()
                .map(move |(vout, output)| (OutPoint::new(txid, vout as u32), output))
        };
        let asset_input = swap_script
            .select_utxo(outputs(), network, Some(txid), SwapTxKind::Claim)?
            .ok_or(Error::Protocol(
                "No Liquid UTXO matched script, asset, amount, and transaction".to_string(),
            ))?;
        let script_pubkey = swap_script.to_address(network)?.script_pubkey();
        let policy_asset = swap_script.resolved_asset_context(network).policy_asset;
        let fee_input = outputs()
            .find(|(outpoint, output)| {
                *outpoint != asset_input.0
                    && output.script_pubkey == script_pubkey
                    && output.asset == Asset::Explicit(policy_asset)
                    && output.value == Value::Explicit(fee_output_sat)
            })
            .ok_or(Error::Protocol(format!(
                "The lockup has no explicit {fee_output_sat} sat L-BTC claim-fee output"
            )))?;
        Ok(Self {
            swap_script,
            output_address,
            asset_input,
            fee_input,
            genesis_hash,
        })
    }

    /// The asset HTLC output this claim spends.
    pub fn asset_outpoint(&self) -> OutPoint {
        self.asset_input.0
    }

    /// The L-BTC claim-fee output this claim spends.
    pub fn fee_outpoint(&self) -> OutPoint {
        self.fee_input.0
    }

    /// The fee the claim pays: the whole claim-fee output.
    pub fn fee(&self) -> u64 {
        match self.fee_input.1.value {
            Value::Explicit(value) => value,
            _ => 0,
        }
    }

    /// Build and sign the claim with the swap key.
    pub async fn sign(&self, preimage: &Preimage, keys: &Keypair) -> Result<Transaction, Error> {
        self.sign_with(preimage, &KeypairSigner::new(*keys)).await
    }

    /// [`Self::sign`] with the swap key behind a [`SpendSigner`].
    pub async fn sign_with(
        &self,
        preimage: &Preimage,
        signer: &dyn SpendSigner,
    ) -> Result<Transaction, Error> {
        let preimage_bytes = preimage.bytes.ok_or(Error::Protocol(
            "Preimage bytes not available - cannot claim without actual preimage".to_string(),
        ))?;
        let claim_script = self.swap_script.claim_script();
        let control_block = self
            .swap_script
            .taproot_spendinfo()?
            .control_block(&(claim_script.clone(), LeafVersion::default()))
            .ok_or_else(|| Error::Taproot("Could not create control block".to_string()))?;
        let witness = |signature: &[u8]| {
            let mut script_witness = Witness::new();
            script_witness.push(signature);
            script_witness.push(preimage_bytes);
            script_witness.push(claim_script.as_bytes());
            script_witness.push(control_block.serialize());
            TxInWitness {
                amount_rangeproof: RangeProof::EMPTY,
                inflation_keys_rangeproof: RangeProof::EMPTY,
                script_witness: script_witness.to_vec().into(),
                pegin_witness: elements::PeginWitness::EMPTY,
            }
        };
        let input = |outpoint: OutPoint| TxIn {
            sequence: Sequence::ZERO,
            previous_output: outpoint,
            script_sig: Script::new(),
            witness: witness(&STUB_SIGNATURE),
            is_pegin: false,
            asset_issuance: AssetIssuance::default(),
        };
        let mut tx = Transaction {
            version: 2,
            lock_time: LockTime::ZERO,
            input: vec![input(self.asset_input.0), input(self.fee_input.0)],
            output: vec![
                self.payout_output()?,
                TxOut::new_fee(self.fee(), self.policy_asset()),
            ],
        };

        // Size with stub signatures: a real one is the same length.
        let min_fee = (tx_size(&tx, false) as u64)
            .saturating_mul(LIQUID_MIN_RELAY_FEE_SAT_PER_KVB)
            .div_ceil(1_000);
        if self.fee() < min_fee {
            return Err(Error::Protocol(format!(
                "The {} sat claim-fee output is below the {min_fee} sat this claim needs to relay",
                self.fee()
            )));
        }

        let leaf_hash = TapLeafHash::from_script(&claim_script, LeafVersion::default());
        let prevouts = [&self.asset_input.1, &self.fee_input.1];
        for index in 0..tx.input.len() {
            let sighash = SighashCache::new(&tx).taproot_script_spend_signature_hash(
                index,
                &Prevouts::All(&prevouts),
                leaf_hash,
                SchnorrSighashType::Default,
                self.genesis_hash,
            )?;
            let sig = SchnorrSig {
                sig: script_path_signature(signer, *sighash.as_byte_array()).await?,
                hash_ty: SchnorrSighashType::Default,
            };
            tx.input[index].witness = witness(&sig.to_vec());
        }
        Ok(tx)
    }

    fn policy_asset(&self) -> elements::AssetId {
        match self.fee_input.1.asset {
            Asset::Explicit(asset) => asset,
            _ => unreachable!("the fee input was selected as explicit"),
        }
    }

    /// The full asset amount to the payout address, blinded when the address
    /// is confidential.
    fn payout_output(&self) -> Result<TxOut, Error> {
        let (asset_id, value) = match (&self.asset_input.1.asset, &self.asset_input.1.value) {
            (Asset::Explicit(asset), Value::Explicit(value)) => (*asset, *value),
            _ => {
                return Err(Error::Protocol(
                    "A claim-fee output claim needs an explicit lockup".to_string(),
                ))
            }
        };
        let script_pubkey = self.output_address.script_pubkey();
        let Some(blinding_pubkey) = self.output_address.blinding_pubkey else {
            let dust = bitcoin::Script::from_bytes(script_pubkey.as_bytes())
                .minimal_non_dust()
                .to_sat();
            if value < dust {
                return Err(Error::Protocol(format!(
                    "Explicit output of {value} sat is below the {dust} sat dust threshold"
                )));
            }
            return Ok(TxOut {
                script_pubkey,
                value: Value::Explicit(value),
                asset: Asset::Explicit(asset_id),
                nonce: elements::confidential::Nonce::Null,
                witness: TxOutWitness::default(),
            });
        };

        // Both inputs are explicit, so their blinding factors are zero; the
        // explicit fee output is the other output the last blinder balances.
        let secp = Secp256k1::new();
        let mut rng = OsRng;
        let explicit_secrets = |asset, value| {
            TxOutSecrets::new(
                asset,
                AssetBlindingFactor::zero(),
                value,
                ValueBlindingFactor::zero(),
            )
        };
        let input_secrets = [
            explicit_secrets(asset_id, value),
            explicit_secrets(self.policy_asset(), self.fee()),
        ];
        let input_blinding_factors: Vec<_> = input_secrets
            .iter()
            .map(|s| (s.value, s.asset_bf, s.value_bf))
            .collect();
        let output_blinding_factors = [(
            self.fee(),
            AssetBlindingFactor::zero(),
            ValueBlindingFactor::zero(),
        )];
        let out_abf = AssetBlindingFactor::new(&mut rng);
        let (blinded_asset, surjection_proof) =
            Asset::Explicit(asset_id).blind(&mut rng, &secp, out_abf, &input_secrets)?;
        let out_vbf = ValueBlindingFactor::last(
            &secp,
            value,
            out_abf,
            &input_blinding_factors,
            &output_blinding_factors,
        );
        let (blinded_value, nonce, rangeproof) = Value::Explicit(value).blind(
            &secp,
            out_vbf,
            blinding_pubkey,
            SecretKey::new(&mut rng),
            &script_pubkey,
            &elements::RangeProofMessage::new(asset_id, out_abf),
        )?;
        Ok(TxOut {
            script_pubkey,
            value: blinded_value,
            asset: blinded_asset,
            nonce,
            witness: TxOutWitness {
                surjection_proof,
                rangeproof,
            },
        })
    }
}

fn tx_size(tx: &Transaction, is_discount_ct: bool) -> usize {
    match is_discount_ct {
        true => tx.discount_vsize(),
        false => tx.vsize(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::AtomicU32, Mutex};

    /// An explicit prevout must not be described with the PSET fields that
    /// only a confidential one can carry.
    ///
    /// `PSET_IN_EXPLICIT_VALUE`/`_ASSET` exist to reveal what a *blinded*
    /// prevout holds, and Elements requires each to travel with the blind
    /// proof tying it to the commitment. An explicit prevout has no commitment,
    /// so those proofs cannot be constructed — writing the fields anyway
    /// produced a PSET that neither Elements Core nor libwally would parse, and
    /// the KaleidoSwap maker mints its Liquid lockups explicit by design, so
    /// this was every L-USDT claim.
    #[test]
    fn an_explicit_prevout_gets_no_explicit_pset_fields() {
        let asset = elements::AssetId::from_str(
            "1111111111111111111111111111111111111111111111111111111111111111",
        )
        .unwrap();
        let witness_utxo = TxOut {
            asset: Asset::Explicit(asset),
            value: Value::Explicit(100_000),
            nonce: elements::confidential::Nonce::Null,
            script_pubkey: elements::Script::new(),
            witness: elements::TxOutWitness::default(),
        };
        let secrets = TxOutSecrets {
            asset,
            asset_bf: AssetBlindingFactor::zero(),
            value: 100_000,
            value_bf: ValueBlindingFactor::zero(),
        };

        let mut input = PsetInput::default();
        describe_input_for_wallet(&mut input, &witness_utxo, &secrets).unwrap();

        assert!(input.asset.is_none(), "explicit asset must be omitted");
        assert!(input.amount.is_none(), "explicit value must be omitted");
        assert!(input.blind_asset_proof.is_none());
        assert!(input.blind_value_proof.is_none());
    }

    /// A confidential prevout round-trips: the fields and proofs we write are
    /// the ones our own verifier accepts.
    ///
    /// This is the branch that actually constructs proofs, and the KaleidoSwap
    /// maker mints its Liquid lockups explicit — so neither the regtest harness
    /// nor the test above reaches it. Without this it is write-only code.
    #[test]
    fn a_confidential_prevout_round_trips_through_its_own_verifier() {
        let secp = Secp256k1::new();
        let asset = elements::AssetId::from_str(
            "1111111111111111111111111111111111111111111111111111111111111111",
        )
        .unwrap();
        let value = 100_000u64;
        let asset_bf = AssetBlindingFactor::new(&mut OsRng);
        let value_bf = ValueBlindingFactor::new(&mut OsRng);

        let asset_commit = Asset::new_confidential(&secp, asset, asset_bf);
        // The value commitment is generated against the asset's generator, not
        // the `Asset` wrapper around it.
        let Asset::Confidential(asset_generator) = asset_commit else {
            unreachable!("new_confidential always yields a confidential asset")
        };
        let value_commit = Value::new_confidential(&secp, value, asset_generator, value_bf);
        let witness_utxo = TxOut {
            asset: asset_commit,
            value: value_commit,
            nonce: elements::confidential::Nonce::Null,
            script_pubkey: elements::Script::new(),
            witness: elements::TxOutWitness::default(),
        };
        let secrets = TxOutSecrets {
            asset,
            asset_bf,
            value,
            value_bf,
        };

        let mut input = PsetInput::default();
        describe_input_for_wallet(&mut input, &witness_utxo, &secrets).unwrap();

        // The explicit fields must be present, and paired with their proofs —
        // one without the other is exactly the PSET no parser will accept.
        assert_eq!(input.asset, Some(asset));
        assert_eq!(input.amount, Some(value));
        assert!(
            input.blind_asset_proof.is_some(),
            "asset proof must accompany the explicit asset"
        );
        assert!(
            input.blind_value_proof.is_some(),
            "value proof must accompany the explicit value"
        );

        // And our own verifier accepts what we just wrote.
        let (seen_asset, seen_value) =
            verify_input_metadata(&secp, &input, &witness_utxo, 0).expect("round trip must verify");
        assert_eq!(seen_asset, asset);
        assert_eq!(seen_value, value);
    }

    fn test_script(
        blinding_key: Option<ZKKeyPair>,
        asset_context: Option<LiquidAssetContext>,
        expected_amount: u64,
    ) -> LiquidSwapScript {
        let secp = Secp256k1::new();
        let receiver = ZKKeyPair::new(&secp, &mut OsRng);
        let sender = ZKKeyPair::new(&secp, &mut OsRng);
        LiquidSwapScript {
            swap_type: SwapType::Submarine,
            side: None,
            funding_addrs: None,
            hashlock: Preimage::random().hash160,
            receiver_pubkey: PublicKey::new(receiver.public_key()),
            locktime: LockTime::from_height(200).unwrap(),
            sender_pubkey: PublicKey::new(sender.public_key()),
            blinding_key,
            asset_context,
            expected_amount,
        }
    }

    fn explicit_output(script: Script, asset: elements::AssetId, value: u64) -> TxOut {
        TxOut {
            asset: Asset::Explicit(asset),
            value: Value::Explicit(value),
            nonce: elements::confidential::Nonce::Null,
            script_pubkey: script,
            witness: TxOutWitness::default(),
        }
    }

    #[macros::test_all]
    fn currency_asset_decoder_accepts_explicit_output_with_zero_blinders() {
        let asset = elements::AssetId::from_str(
            "1111111111111111111111111111111111111111111111111111111111111111",
        )
        .unwrap();
        let output = explicit_output(Script::new(), asset, 42);

        let secrets = decode_swap_output(&output, None, asset).unwrap();

        assert_eq!(secrets.asset, asset);
        assert_eq!(secrets.value, 42);
        assert_eq!(secrets.asset_bf, AssetBlindingFactor::zero());
        assert_eq!(secrets.value_bf, ValueBlindingFactor::zero());
    }

    #[macros::test_all]
    fn currency_asset_decoder_rejects_wrong_asset_key_and_mixed_encoding() {
        let secp = Secp256k1::new();
        let asset = LiquidChain::LiquidRegtest.bitcoin();
        let other = elements::AssetId::from_str(
            "1111111111111111111111111111111111111111111111111111111111111111",
        )
        .unwrap();
        let explicit = explicit_output(Script::new(), asset, 42);
        let key = ZKKeyPair::new(&secp, &mut OsRng);

        assert!(decode_swap_output(&explicit, None, other).is_err());
        assert!(decode_swap_output(&explicit, Some(key.secret_key()), asset).is_err());

        let mixed = TxOut {
            asset: Asset::new_confidential(&secp, asset, AssetBlindingFactor::zero()),
            ..explicit
        };
        assert!(decode_swap_output(&mixed, None, asset).is_err());
    }

    #[macros::test_all]
    fn explicit_and_confidential_address_validation_is_strict() {
        let secp = Secp256k1::new();
        let key = ZKKeyPair::new(&secp, &mut OsRng);
        let explicit = test_script(None, None, 42);
        let mut confidential = explicit.clone();
        confidential.blinding_key = Some(key);
        let explicit_address = explicit.to_address(LiquidChain::LiquidRegtest).unwrap();
        let confidential_address = confidential.to_address(LiquidChain::LiquidRegtest).unwrap();

        explicit
            .validate_address(LiquidChain::LiquidRegtest, explicit_address.to_string())
            .unwrap();
        confidential
            .validate_address(LiquidChain::LiquidRegtest, confidential_address.to_string())
            .unwrap();
        assert!(explicit
            .validate_address(LiquidChain::LiquidRegtest, confidential_address.to_string(),)
            .is_err());
        assert!(confidential
            .validate_address(LiquidChain::LiquidRegtest, explicit_address.to_string(),)
            .is_err());
    }

    #[macros::test_all]
    fn currency_validation_pins_lusdt_and_accepts_both_lbtc_encodings() {
        let network = LiquidChain::LiquidRegtest;
        let policy_asset = network.bitcoin();
        let expected_lusdt = elements::AssetId::from_str(
            "1111111111111111111111111111111111111111111111111111111111111111",
        )
        .unwrap();
        let unexpected_asset = elements::AssetId::from_str(
            "2222222222222222222222222222222222222222222222222222222222222222",
        )
        .unwrap();
        let expected_context = LiquidAssetContext {
            swap_asset: expected_lusdt,
            policy_asset,
        };

        let lusdt = test_script(None, Some(expected_context), 42);
        lusdt
            .validate_currency(network, Currency::LUsdt, Some(expected_context))
            .unwrap();
        assert!(lusdt
            .validate_currency(network, Currency::LUsdt, None)
            .is_err());

        let substituted = test_script(
            None,
            Some(LiquidAssetContext {
                swap_asset: unexpected_asset,
                policy_asset,
            }),
            42,
        );
        assert!(substituted
            .validate_currency(network, Currency::LUsdt, Some(expected_context))
            .is_err());

        let secp = Secp256k1::new();
        let confidential_lusdt = test_script(
            Some(ZKKeyPair::new(&secp, &mut OsRng)),
            Some(expected_context),
            42,
        );
        assert!(confidential_lusdt
            .validate_currency(network, Currency::LUsdt, Some(expected_context))
            .is_err());

        let explicit_lbtc = test_script(None, None, 42);
        explicit_lbtc
            .validate_currency(network, Currency::LBtc, None)
            .unwrap();

        let confidential_lbtc = test_script(Some(ZKKeyPair::new(&secp, &mut OsRng)), None, 42);
        confidential_lbtc
            .validate_currency(network, Currency::LBtc, None)
            .unwrap();
    }

    #[test]
    fn trusted_lusdt_comes_from_the_network_or_the_caller_never_the_pair_card() {
        use crate::network::{BitcoinChain, Chain, LIQUID_USDT_ASSET_ID};

        let canonical = elements::AssetId::from_str(LIQUID_USDT_ASSET_ID).unwrap();
        let deployed = elements::AssetId::from_str(
            "1111111111111111111111111111111111111111111111111111111111111111",
        )
        .unwrap();
        let other = "2222222222222222222222222222222222222222222222222222222222222222";

        // Mainnet: the canonical USDt, with or without an agreeing pin; any
        // other pin is refused even if a pair card agrees with it.
        let mainnet = LiquidAssetContext::trusted_lusdt(LiquidChain::Liquid, None).unwrap();
        assert_eq!(mainnet.swap_asset, canonical);
        assert_eq!(mainnet.policy_asset, LiquidChain::Liquid.bitcoin());
        assert_eq!(
            LiquidAssetContext::trusted_lusdt(LiquidChain::Liquid, Some(LIQUID_USDT_ASSET_ID))
                .unwrap()
                .cross_check_pair_card(Some(mainnet))
                .unwrap(),
            mainnet
        );
        let substituted_card = LiquidAssetContext {
            swap_asset: elements::AssetId::from_str(other).unwrap(),
            policy_asset: LiquidChain::Liquid.bitcoin(),
        };
        let err = LiquidAssetContext::trusted_lusdt(LiquidChain::Liquid, Some(other)).unwrap_err();
        assert!(err.to_string().contains("canonical"), "{err}");
        let err = mainnet
            .cross_check_pair_card(Some(substituted_card))
            .unwrap_err();
        assert!(err.to_string().contains("pair card"), "{err}");

        // Testnet and regtest have no canonical asset: the pin is required,
        // and a blank pin is no pin.
        for network in [LiquidChain::LiquidTestnet, LiquidChain::LiquidRegtest] {
            for pin in [None, Some(""), Some("  ")] {
                let err = LiquidAssetContext::trusted_lusdt(network, pin).unwrap_err();
                assert!(err.to_string().contains("lusdt_asset_id"), "{err}");
            }
        }
        let regtest = LiquidAssetContext::trusted_lusdt(
            LiquidChain::LiquidRegtest,
            Some(&format!(" {deployed} ")),
        )
        .unwrap();
        assert_eq!(regtest.swap_asset, deployed);
        assert_eq!(regtest.policy_asset, LiquidChain::LiquidRegtest.bitcoin());

        // The pair card is only cross-checked against the pin.
        assert_eq!(regtest.cross_check_pair_card(None).unwrap(), regtest);
        assert_eq!(
            regtest.cross_check_pair_card(Some(regtest)).unwrap(),
            regtest
        );
        for card in [
            LiquidAssetContext {
                swap_asset: elements::AssetId::from_str(other).unwrap(),
                policy_asset: regtest.policy_asset,
            },
            LiquidAssetContext {
                swap_asset: deployed,
                policy_asset: deployed,
            },
        ] {
            let err = regtest.cross_check_pair_card(Some(card)).unwrap_err();
            assert!(err.to_string().contains("pair card"), "{err}");
        }

        // A pin that is L-BTC, or not an asset id at all, is refused.
        let err = LiquidAssetContext::trusted_lusdt(
            LiquidChain::LiquidRegtest,
            Some(&LiquidChain::LiquidRegtest.bitcoin().to_string()),
        )
        .unwrap_err();
        assert!(err.to_string().contains("L-BTC"), "{err}");
        assert!(
            LiquidAssetContext::trusted_lusdt(LiquidChain::LiquidRegtest, Some("not-hex")).is_err()
        );

        // The swap-shaped helper picks the L-USDT side and skips other pairs.
        let btc = Chain::Bitcoin(BitcoinChain::BitcoinRegtest);
        let liquid = Chain::Liquid(LiquidChain::LiquidRegtest);
        let pin = deployed.to_string();
        assert_eq!(
            LiquidAssetContext::trusted_lusdt_for_swap(
                btc,
                liquid,
                Currency::Btc,
                Currency::LUsdt,
                Some(&pin)
            )
            .unwrap(),
            Some(regtest)
        );
        assert_eq!(
            LiquidAssetContext::trusted_lusdt_for_swap(
                liquid,
                btc,
                Currency::LUsdt,
                Currency::Btc,
                Some(&pin)
            )
            .unwrap(),
            Some(regtest)
        );
        assert_eq!(
            LiquidAssetContext::trusted_lusdt_for_swap(
                btc,
                liquid,
                Currency::Btc,
                Currency::LBtc,
                None
            )
            .unwrap(),
            None
        );
        assert!(LiquidAssetContext::trusted_lusdt_for_swap(
            btc,
            liquid,
            Currency::Btc,
            Currency::LUsdt,
            None
        )
        .is_err());
        assert!(LiquidAssetContext::trusted_lusdt_for_swap(
            btc,
            btc,
            Currency::Btc,
            Currency::LUsdt,
            Some(&pin)
        )
        .is_err());
    }

    #[test]
    fn mainnet_lusdt_responses_must_carry_the_canonical_asset_whatever_was_expected() {
        use crate::network::LIQUID_USDT_ASSET_ID;

        let network = LiquidChain::Liquid;
        let canonical = LiquidAssetContext {
            swap_asset: elements::AssetId::from_str(LIQUID_USDT_ASSET_ID).unwrap(),
            policy_asset: network.bitcoin(),
        };
        let substituted = LiquidAssetContext {
            swap_asset: elements::AssetId::from_str(
                "2222222222222222222222222222222222222222222222222222222222222222",
            )
            .unwrap(),
            policy_asset: network.bitcoin(),
        };

        test_script(None, Some(canonical), 42)
            .validate_currency(network, Currency::LUsdt, Some(canonical))
            .unwrap();
        // A raw caller that trusted a substituted pair card and passes its
        // context straight through is still refused on mainnet.
        assert!(test_script(None, Some(substituted), 42)
            .validate_currency(network, Currency::LUsdt, Some(substituted))
            .is_err());
    }

    fn legacy_swap_tx(
        swap_script: LiquidSwapScript,
        output_address: Address,
        funding_utxo: TxOut,
    ) -> LiquidSwapTx {
        LiquidSwapTx {
            kind: SwapTxKind::Claim,
            swap_script,
            output_address,
            additional_outputs: Vec::new(),
            funding_outpoint: OutPoint::new(elements::Txid::from_byte_array([0; 32]), 0),
            funding_utxo,
            genesis_hash: BlockHash::from_byte_array([0; 32]),
        }
    }

    fn confidential_output(
        secp: &Secp256k1<elements::secp256k1_zkp::All>,
        rng: &mut OsRng,
        script_pubkey: Script,
        blinder: &ZKKeyPair,
        asset: elements::AssetId,
        value: u64,
    ) -> TxOut {
        let abf = AssetBlindingFactor::new(rng);
        let (blinded_value, nonce, rangeproof) = Value::Explicit(value)
            .blind(
                secp,
                ValueBlindingFactor::new(rng),
                blinder.public_key(),
                SecretKey::new(rng),
                &script_pubkey,
                &elements::RangeProofMessage::new(asset, abf),
            )
            .unwrap();
        TxOut {
            asset: Asset::new_confidential(secp, asset, abf),
            value: blinded_value,
            nonce,
            script_pubkey,
            witness: TxOutWitness {
                surjection_proof: SurjectionProof::EMPTY,
                rangeproof,
            },
        }
    }

    /// The commitment Elements tallies for this output. An explicit value
    /// commits with the unblinded asset generator and a zero blinding factor.
    fn value_commitment(
        secp: &Secp256k1<elements::secp256k1_zkp::All>,
        txout: &TxOut,
        asset: elements::AssetId,
    ) -> elements::secp256k1_zkp::PedersenCommitment {
        let value = match txout.value {
            Value::Confidential(commitment) => return commitment,
            Value::Explicit(value) => value,
            Value::Null => panic!("swap outputs always carry a value"),
        };
        match Value::new_confidential_from_assetid(
            secp,
            value,
            asset,
            ValueBlindingFactor::zero(),
            AssetBlindingFactor::zero(),
        ) {
            Value::Confidential(commitment) => commitment,
            _ => unreachable!("new_confidential_from_assetid always commits"),
        }
    }

    fn fee_output_claim_fixture(
        fee_output_sat: u64,
    ) -> (
        LiquidSwapScript,
        Transaction,
        Keypair,
        Preimage,
        elements::AssetId,
    ) {
        let network = LiquidChain::LiquidRegtest;
        let swap_asset = elements::AssetId::from_str(
            "1111111111111111111111111111111111111111111111111111111111111111",
        )
        .unwrap();
        let secp = bitcoin::secp256k1::Secp256k1::new();
        let keys = Keypair::new(&secp, &mut OsRng);
        let sender_keys = Keypair::new(&secp, &mut OsRng);
        let preimage = Preimage::random();
        let script = LiquidSwapScript {
            swap_type: SwapType::ReverseSubmarine,
            side: None,
            funding_addrs: None,
            hashlock: preimage.hash160,
            receiver_pubkey: PublicKey::new(keys.public_key()),
            locktime: LockTime::from_height(200).unwrap(),
            sender_pubkey: PublicKey::new(sender_keys.public_key()),
            blinding_key: None,
            asset_context: Some(LiquidAssetContext {
                swap_asset,
                policy_asset: network.bitcoin(),
            }),
            expected_amount: 5_000_000,
        };
        let htlc = script.to_address(network).unwrap().script_pubkey();
        let lockup_tx = Transaction {
            version: 2,
            lock_time: LockTime::ZERO,
            input: vec![],
            output: vec![
                explicit_output(htlc.clone(), swap_asset, 5_000_000),
                explicit_output(htlc, network.bitcoin(), fee_output_sat),
            ],
        };
        (script, lockup_tx, keys, preimage, swap_asset)
    }

    fn fee_output_claim(
        script: LiquidSwapScript,
        lockup_tx: &Transaction,
        payout: &Address,
        fee_output_sat: u64,
    ) -> Result<LiquidFeeOutputClaim, Error> {
        LiquidFeeOutputClaim::new(
            script,
            &payout.to_string(),
            LiquidChain::LiquidRegtest,
            lockup_tx,
            fee_output_sat,
            BlockHash::from_byte_array([0; 32]),
        )
    }

    /// The claim spends both HTLC outputs, pays the full asset amount to a
    /// confidential payout, burns the L-BTC output as the fee, balances, and
    /// carries a valid script-path signature on each input.
    #[macros::async_test_all]
    async fn a_fee_output_claim_needs_no_wallet_input() {
        let network = LiquidChain::LiquidRegtest;
        let secp = Secp256k1::new();
        let (script, lockup_tx, keys, preimage, swap_asset) = fee_output_claim_fixture(400);
        let payout_blinder = ZKKeyPair::new(&secp, &mut OsRng);
        let payout = script
            .to_address(network)
            .unwrap()
            .to_confidential(payout_blinder.public_key());
        let claim = fee_output_claim(script.clone(), &lockup_tx, &payout, 400).unwrap();
        assert_eq!(claim.asset_outpoint().vout, 0);
        assert_eq!(claim.fee_outpoint().vout, 1);
        assert_eq!(claim.fee(), 400);

        let tx = claim.sign(&preimage, &keys).await.unwrap();
        assert_eq!(tx.input.len(), 2);
        assert_eq!(tx.output.len(), 2);
        assert!(tx.output[1].is_fee());
        assert_eq!(tx.output[1].value, Value::Explicit(400));
        let secrets = tx.output[0]
            .unblind(&secp, payout_blinder.secret_key())
            .unwrap();
        assert_eq!((secrets.asset, secrets.value), (swap_asset, 5_000_000));
        assert!(elements::secp256k1_zkp::verify_commitments_sum_to_equal(
            &secp,
            &[
                value_commitment(&secp, &lockup_tx.output[0], swap_asset),
                value_commitment(&secp, &lockup_tx.output[1], network.bitcoin()),
            ],
            &[
                value_commitment(&secp, &tx.output[0], swap_asset),
                value_commitment(&secp, &tx.output[1], network.bitcoin()),
            ],
        ));

        let leaf_hash = TapLeafHash::from_script(&script.claim_script(), LeafVersion::default());
        let prevouts = [&lockup_tx.output[0], &lockup_tx.output[1]];
        for (index, input) in tx.input.iter().enumerate() {
            let witness = input.witness.script_witness.clone();
            assert_eq!(witness[1], preimage.bytes.unwrap().to_vec());
            let sighash = SighashCache::new(&tx)
                .taproot_script_spend_signature_hash(
                    index,
                    &Prevouts::All(&prevouts),
                    leaf_hash,
                    SchnorrSighashType::Default,
                    BlockHash::from_byte_array([0; 32]),
                )
                .unwrap();
            let sig = elements::secp256k1_zkp::schnorr::Signature::from_slice(&witness[0]).unwrap();
            secp.verify_schnorr(
                &sig,
                &Message::from_digest_slice(sighash.as_byte_array()).unwrap(),
                &keys.x_only_public_key().0,
            )
            .unwrap();
        }
    }

    #[macros::async_test_all]
    async fn a_fee_output_claim_to_an_explicit_address_stays_explicit() {
        let (script, lockup_tx, keys, preimage, swap_asset) = fee_output_claim_fixture(400);
        let payout = script
            .to_address(LiquidChain::LiquidRegtest)
            .unwrap()
            .to_unconfidential();
        let tx = fee_output_claim(script, &lockup_tx, &payout, 400)
            .unwrap()
            .sign(&preimage, &keys)
            .await
            .unwrap();
        assert_eq!(tx.output[0].asset, Asset::Explicit(swap_asset));
        assert_eq!(tx.output[0].value, Value::Explicit(5_000_000));
    }

    #[macros::async_test_all]
    async fn a_fee_output_claim_refuses_a_missing_or_short_fee_output() {
        let (script, lockup_tx, keys, preimage, _) = fee_output_claim_fixture(400);
        let payout = script
            .to_address(LiquidChain::LiquidRegtest)
            .unwrap()
            .to_unconfidential();
        // The advertised amount must match the output exactly.
        assert!(fee_output_claim(script.clone(), &lockup_tx, &payout, 401).is_err());
        assert!(fee_output_claim(script.clone(), &lockup_tx, &payout, 0).is_err());

        // An output too small to relay the claim is refused before signing.
        let (script, lockup_tx, _, _, _) = fee_output_claim_fixture(1);
        let error = fee_output_claim(script, &lockup_tx, &payout, 1)
            .unwrap()
            .sign(&preimage, &keys)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("below"), "{error}");
    }

    #[macros::test_all]
    fn a_fee_output_claim_is_only_for_non_policy_lockups() {
        let network = LiquidChain::LiquidRegtest;
        let (mut script, lockup_tx, _, _, _) = fee_output_claim_fixture(400);
        let payout = script.to_address(network).unwrap().to_unconfidential();
        script.asset_context = Some(LiquidAssetContext {
            swap_asset: network.bitcoin(),
            policy_asset: network.bitcoin(),
        });
        assert!(fee_output_claim(script, &lockup_tx, &payout, 400).is_err());
    }

    /// Every blinding factor is zero, so the payout carries no proofs at all.
    #[macros::test_all]
    fn explicit_lbtc_payout_to_explicit_destination_stays_explicit() {
        let network = LiquidChain::LiquidRegtest;
        let policy_asset = network.bitcoin();
        let secp = Secp256k1::new();
        let mut rng = OsRng;

        let script = test_script(None, None, 100_000);
        let htlc_address = script.to_address(network).unwrap();
        let funding_utxo = explicit_output(htlc_address.script_pubkey(), policy_asset, 100_000);
        let tx = legacy_swap_tx(script, htlc_address, funding_utxo.clone());

        let (payment, fee) = tx.build_payout_outputs(&secp, &mut rng, 1_000).unwrap();
        let payment = &payment[0];

        assert_eq!(payment.asset, Asset::Explicit(policy_asset));
        assert_eq!(payment.value, Value::Explicit(99_000));
        assert!(payment.nonce.is_null());
        assert!(payment.witness.surjection_proof.is_empty());
        assert!(payment.witness.rangeproof.is_empty());
        assert_eq!(fee.asset, Asset::Explicit(policy_asset));
        assert_eq!(fee.value, Value::Explicit(1_000));

        assert!(elements::secp256k1_zkp::verify_commitments_sum_to_equal(
            &secp,
            &[value_commitment(&secp, &funding_utxo, policy_asset)],
            &[
                value_commitment(&secp, payment, policy_asset),
                value_commitment(&secp, &fee, policy_asset),
            ],
        ));
    }

    #[macros::test_all]
    fn explicit_payout_takes_explicit_additional_outputs_only() {
        let network = LiquidChain::LiquidRegtest;
        let policy_asset = network.bitcoin();
        let secp = Secp256k1::new();
        let mut rng = OsRng;

        let script = test_script(None, None, 100_000);
        let htlc_address = script.to_address(network).unwrap();
        let funding_utxo = explicit_output(htlc_address.script_pubkey(), policy_asset, 100_000);
        let extra = test_script(None, None, 0).to_address(network).unwrap();
        let tx = legacy_swap_tx(script, htlc_address.clone(), funding_utxo)
            .with_additional_outputs(vec![(extra.clone(), 2_000)]);

        let (payment, fee) = tx.build_payout_outputs(&secp, &mut rng, 1_000).unwrap();
        assert_eq!(payment.len(), 2);
        assert_eq!(payment[0].value, Value::Explicit(97_000));
        assert_eq!(payment[1].script_pubkey, extra.script_pubkey());
        assert_eq!(payment[1].value, Value::Explicit(2_000));
        assert_eq!(fee.value, Value::Explicit(1_000));

        let blinder = ZKKeyPair::new(&secp, &mut OsRng);
        let confidential_extra = elements::Address::from_script(
            &extra.script_pubkey(),
            Some(blinder.public_key()),
            network.into(),
        )
        .unwrap();
        let err = tx
            .with_additional_outputs(vec![(confidential_extra, 2_000)])
            .build_payout_outputs(&secp, &mut rng, 1_000)
            .unwrap_err();
        assert!(err.message().contains("must be explicit"));
    }

    /// An explicit HTLC can still fund a blinded payout: the input contributes
    /// zero blinding factors and `ValueBlindingFactor::last` balances the rest.
    #[macros::test_all]
    fn explicit_lbtc_payout_to_confidential_destination_balances() {
        let network = LiquidChain::LiquidRegtest;
        let policy_asset = network.bitcoin();
        let secp = Secp256k1::new();
        let mut rng = OsRng;

        let script = test_script(None, None, 100_000);
        let htlc_address = script.to_address(network).unwrap();
        let destination_blinder = ZKKeyPair::new(&secp, &mut rng);
        let destination = htlc_address
            .clone()
            .to_confidential(destination_blinder.public_key());
        let funding_utxo = explicit_output(htlc_address.script_pubkey(), policy_asset, 100_000);
        let tx = legacy_swap_tx(script, destination, funding_utxo.clone());

        let (payment, fee) = tx.build_payout_outputs(&secp, &mut rng, 1_000).unwrap();
        let payment = &payment[0];

        assert!(payment.asset.is_confidential());
        assert!(payment.value.is_confidential());
        assert!(!payment.witness.surjection_proof.is_empty());
        assert!(!payment.witness.rangeproof.is_empty());
        assert_eq!(fee.value, Value::Explicit(1_000));

        // Only the destination can open the payout, and it holds the full amount.
        let secrets = payment
            .unblind(&secp, destination_blinder.secret_key())
            .unwrap();
        assert_eq!(secrets.asset, policy_asset);
        assert_eq!(secrets.value, 99_000);

        assert!(elements::secp256k1_zkp::verify_commitments_sum_to_equal(
            &secp,
            &[value_commitment(&secp, &funding_utxo, policy_asset)],
            &[
                value_commitment(&secp, payment, policy_asset),
                value_commitment(&secp, &fee, policy_asset),
            ],
        ));
    }

    /// Regression guard for the pre-existing confidential L-BTC flow.
    #[macros::test_all]
    fn confidential_lbtc_payout_to_confidential_destination_balances() {
        let network = LiquidChain::LiquidRegtest;
        let policy_asset = network.bitcoin();
        let secp = Secp256k1::new();
        let mut rng = OsRng;

        let htlc_blinder = ZKKeyPair::new(&secp, &mut rng);
        let script = test_script(Some(htlc_blinder), None, 100_000);
        let htlc_address = script.to_address(network).unwrap();
        let destination_blinder = ZKKeyPair::new(&secp, &mut rng);
        let destination = htlc_address
            .clone()
            .to_confidential(destination_blinder.public_key());
        let funding_utxo = confidential_output(
            &secp,
            &mut rng,
            htlc_address.script_pubkey(),
            &htlc_blinder,
            policy_asset,
            100_000,
        );
        let tx = legacy_swap_tx(script, destination, funding_utxo.clone());

        let (payment, fee) = tx.build_payout_outputs(&secp, &mut rng, 1_000).unwrap();
        let payment = &payment[0];

        let secrets = payment
            .unblind(&secp, destination_blinder.secret_key())
            .unwrap();
        assert_eq!(secrets.asset, policy_asset);
        assert_eq!(secrets.value, 99_000);

        assert!(elements::secp256k1_zkp::verify_commitments_sum_to_equal(
            &secp,
            &[value_commitment(&secp, &funding_utxo, policy_asset)],
            &[
                value_commitment(&secp, payment, policy_asset),
                value_commitment(&secp, &fee, policy_asset),
            ],
        ));
    }

    /// The one pairing that cannot balance: the input's blinding factors would
    /// have no blinded output to absorb them.
    #[macros::test_all]
    fn confidential_lbtc_payout_to_explicit_destination_is_rejected() {
        let network = LiquidChain::LiquidRegtest;
        let policy_asset = network.bitcoin();
        let secp = Secp256k1::new();
        let mut rng = OsRng;

        let htlc_blinder = ZKKeyPair::new(&secp, &mut rng);
        let script = test_script(Some(htlc_blinder), None, 100_000);
        let htlc_address = script.to_address(network).unwrap();
        let funding_utxo = confidential_output(
            &secp,
            &mut rng,
            htlc_address.script_pubkey(),
            &htlc_blinder,
            policy_asset,
            100_000,
        );
        let tx = legacy_swap_tx(script, htlc_address.to_unconfidential(), funding_utxo);

        assert!(tx.build_payout_outputs(&secp, &mut rng, 1_000).is_err());
    }

    /// Explicit L-BTC must reach the legacy single-input builder, not the
    /// caller-funded PSET flow, and that builder must be able to serve it.
    #[macros::test_all]
    fn explicit_lbtc_claim_and_refund_are_constructible() {
        let network = LiquidChain::LiquidRegtest;
        let policy_asset = network.bitcoin();
        let secp = Secp256k1::new();
        let preimage = Preimage::random();

        for context in [
            None,
            Some(LiquidAssetContext {
                swap_asset: policy_asset,
                policy_asset,
            }),
        ] {
            let script = test_script(None, context, 100_000);
            script
                .validate_currency(network, Currency::LBtc, None)
                .unwrap();
            assert!(!script.requires_caller_funded_pset());

            let htlc_address = script.to_address(network).unwrap();
            let destination = htlc_address
                .clone()
                .to_confidential(ZKKeyPair::new(&secp, &mut OsRng).public_key());
            let funding_utxo = explicit_output(htlc_address.script_pubkey(), policy_asset, 100_000);

            let mut claim_tx = legacy_swap_tx(script.clone(), destination.clone(), funding_utxo);
            claim_tx.create_claim(&preimage, 1_000, false).unwrap();
            claim_tx.create_claim(&preimage, 1_000, true).unwrap();

            claim_tx.kind = SwapTxKind::Refund;
            claim_tx.create_refund(1_000, false).unwrap();
            claim_tx.create_refund(1_000, true).unwrap();
        }
    }

    #[macros::async_test_all]
    async fn caller_funded_pset_refuses_additional_outputs() {
        let network = LiquidChain::LiquidRegtest;
        let script = crate::swaps::SwapScript::from_liquid(test_script(
            None,
            Some(LiquidAssetContext {
                swap_asset: elements::AssetId::from_str(
                    "1111111111111111111111111111111111111111111111111111111111111111",
                )
                .unwrap(),
                policy_asset: network.bitcoin(),
            }),
            42,
        ));
        let extra = test_script(None, None, 0).to_address(network).unwrap();
        let chain_client = crate::swaps::ChainClient::new();
        let boltz_api = BoltzApiClientV2::new("http://127.0.0.1:1/v2".to_string(), None).unwrap();

        let error = script
            .prepare_liquid_claim(crate::swaps::LiquidPsetParams {
                output_address: extra.to_string(),
                max_fee: 1_000,
                quoted_fee_cap: 1_000,
                swap_id: "swap".to_string(),
                chain_client: &chain_client,
                boltz_api: &boltz_api,
                options: Some(
                    crate::swaps::TransactionOptions::default()
                        .with_additional_outputs(vec![(extra.to_string(), 1_000)]),
                ),
            })
            .await
            .unwrap_err();

        assert!(error.message().contains("do not take additional outputs"));
    }

    #[macros::test_all]
    fn explicit_payout_rejects_a_zero_primary() {
        let network = LiquidChain::LiquidRegtest;
        let policy_asset = network.bitcoin();
        let secp = Secp256k1::new();
        let mut rng = OsRng;

        let script = test_script(None, None, 100_000);
        let htlc_address = script.to_address(network).unwrap();
        let funding_utxo = explicit_output(htlc_address.script_pubkey(), policy_asset, 100_000);
        let extra = test_script(None, None, 0).to_address(network).unwrap();
        let tx = legacy_swap_tx(script, htlc_address, funding_utxo)
            .with_additional_outputs(vec![(extra, 99_000)]);

        let error = tx.build_payout_outputs(&secp, &mut rng, 1_000).unwrap_err();
        assert!(error.message().contains("Primary output value is zero"));

        let script = test_script(None, None, 100_000);
        let htlc_address = script.to_address(network).unwrap();
        let funding_utxo = explicit_output(htlc_address.script_pubkey(), policy_asset, 100_000);
        let extra = test_script(None, None, 0).to_address(network).unwrap();
        let error = legacy_swap_tx(script, htlc_address, funding_utxo)
            .with_additional_outputs(vec![(extra, 98_900)])
            .build_payout_outputs(&secp, &mut rng, 1_000)
            .unwrap_err();
        assert!(error.message().contains("dust threshold"));
    }

    #[macros::test_all]
    fn shared_partial_sign_rejects_lusdt_before_parsing_server_data() {
        let network = LiquidChain::LiquidRegtest;
        let script = test_script(
            None,
            Some(LiquidAssetContext {
                swap_asset: elements::AssetId::from_str(
                    "1111111111111111111111111111111111111111111111111111111111111111",
                )
                .unwrap(),
                policy_asset: network.bitcoin(),
            }),
            42,
        );
        let keys = Keypair::new(&bitcoin::secp256k1::Secp256k1::new(), &mut OsRng);

        let error = script
            .partial_sign(&keys, "invalid nonce", "invalid hash")
            .unwrap_err();

        assert!(error
            .message()
            .contains("Cooperative Liquid signing is disabled for L-USDT"));
    }

    #[macros::test_all]
    fn utxo_selection_skips_decoys_and_requires_script_asset_amount_and_txid() {
        let network = LiquidChain::LiquidRegtest;
        let swap_asset = elements::AssetId::from_str(
            "1111111111111111111111111111111111111111111111111111111111111111",
        )
        .unwrap();
        let script = test_script(
            None,
            Some(LiquidAssetContext {
                swap_asset,
                policy_asset: network.bitcoin(),
            }),
            42,
        );
        let swap_spk = script.to_address(network).unwrap().script_pubkey();
        let expected_txid = elements::Txid::from_str(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .unwrap();
        let other_txid = elements::Txid::from_str(
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        )
        .unwrap();
        let candidates = vec![
            (
                OutPoint::new(expected_txid, 0),
                explicit_output(swap_spk.clone(), network.bitcoin(), 42),
            ),
            (
                OutPoint::new(expected_txid, 1),
                explicit_output(swap_spk.clone(), swap_asset, 41),
            ),
            (
                OutPoint::new(other_txid, 2),
                explicit_output(swap_spk.clone(), swap_asset, 42),
            ),
            (
                OutPoint::new(expected_txid, 3),
                explicit_output(swap_spk, swap_asset, 42),
            ),
        ];

        let selected = script
            .select_utxo(candidates, network, Some(expected_txid), SwapTxKind::Claim)
            .unwrap()
            .unwrap();

        assert_eq!(selected.0, OutPoint::new(expected_txid, 3));
    }

    #[macros::test_all]
    fn refunds_accept_the_actual_amount_and_claims_remain_exact() {
        let network = LiquidChain::LiquidRegtest;
        let policy_asset = network.bitcoin();
        let swap_asset = elements::AssetId::from_str(
            "1111111111111111111111111111111111111111111111111111111111111111",
        )
        .unwrap();
        let outpoint = OutPoint::new(elements::Txid::from_byte_array([0; 32]), 0);
        let legacy = test_script(None, Some(LiquidAssetContext::legacy_lbtc(network)), 42);
        let lusdt = test_script(
            None,
            Some(LiquidAssetContext {
                swap_asset,
                policy_asset,
            }),
            42,
        );

        for (script, asset) in [(&legacy, policy_asset), (&lusdt, swap_asset)] {
            let lockup = |value| {
                explicit_output(
                    script.to_address(network).unwrap().script_pubkey(),
                    asset,
                    value,
                )
            };
            for value in [21, 63] {
                assert!(script
                    .select_utxo(
                        vec![(outpoint, lockup(value))],
                        network,
                        None,
                        SwapTxKind::Refund,
                    )
                    .unwrap()
                    .is_some());
                assert!(script
                    .select_utxo(
                        vec![(outpoint, lockup(value))],
                        network,
                        None,
                        SwapTxKind::Claim,
                    )
                    .unwrap_err()
                    .to_string()
                    .contains("Liquid swap amount mismatch"));
            }
            assert!(script
                .select_utxo(
                    vec![(outpoint, lockup(0))],
                    network,
                    None,
                    SwapTxKind::Refund,
                )
                .is_err());

            // Among several outputs a refund takes the quoted amount, and
            // without one the largest, wherever it sits in the list.
            let at = |vout| OutPoint::new(elements::Txid::from_byte_array([0; 32]), vout);
            let pick = |values: &[u64]| {
                let candidates = values
                    .iter()
                    .enumerate()
                    .map(|(vout, value)| (at(vout as u32), lockup(*value)))
                    .collect::<Vec<_>>();
                script
                    .select_utxo(candidates, network, None, SwapTxKind::Refund)
                    .unwrap()
                    .unwrap()
                    .0
            };
            assert_eq!(pick(&[1, 42, 63]), at(1));
            assert_eq!(pick(&[1, 21, 5]), at(1));
            assert_eq!(pick(&[0, 7]), at(1));
        }
    }

    struct PreparedClaimChain {
        tip: AtomicU32,
        status: Mutex<Option<crate::network::OutputStatus>>,
        queries: Mutex<Vec<(OutPoint, Script)>>,
    }

    impl PreparedClaimChain {
        fn claimable() -> Self {
            Self {
                tip: AtomicU32::new(100),
                status: Mutex::new(Some(crate::network::OutputStatus {
                    block_height: Some(100),
                    spend: crate::network::OutputSpend::Unspent,
                })),
                queries: Mutex::new(Vec::new()),
            }
        }

        fn set_tip(&self, tip: u32) {
            self.tip.store(tip, Ordering::Release);
        }

        fn set_spend(&self, spend: crate::network::OutputSpend) {
            self.status.lock().unwrap().as_mut().unwrap().spend = spend;
        }
    }

    #[macros::async_trait]
    impl LiquidClient for PreparedClaimChain {
        async fn get_address_utxos(
            &self,
            _address: &elements::Address,
        ) -> Result<Vec<(OutPoint, TxOut)>, Error> {
            unreachable!()
        }

        async fn get_genesis_hash(&self) -> Result<BlockHash, Error> {
            Ok(BlockHash::from_byte_array([0; 32]))
        }

        async fn get_tx(&self, _txid: elements::Txid) -> Result<Transaction, Error> {
            unreachable!()
        }

        async fn broadcast_tx(&self, _signed_tx: &Transaction) -> Result<String, Error> {
            unreachable!()
        }

        async fn get_tip_height(&self) -> Result<u32, Error> {
            Ok(self.tip.load(Ordering::Acquire))
        }

        async fn get_output_status(
            &self,
            outpoint: &OutPoint,
            script_pubkey: &Script,
        ) -> Result<Option<crate::network::OutputStatus>, Error> {
            self.queries
                .lock()
                .unwrap()
                .push((*outpoint, script_pubkey.clone()));
            Ok(*self.status.lock().unwrap())
        }

        fn network(&self) -> LiquidChain {
            LiquidChain::LiquidRegtest
        }
    }

    fn prepared_lusdt_claim() -> (
        PreparedLiquidSpend,
        elements::AssetId,
        elements::AssetId,
        Keypair,
        Preimage,
    ) {
        prepared_lusdt_claim_for(None)
    }

    fn prepared_lusdt_claim_for(
        payment_blinding_key: Option<elements::secp256k1_zkp::PublicKey>,
    ) -> (
        PreparedLiquidSpend,
        elements::AssetId,
        elements::AssetId,
        Keypair,
        Preimage,
    ) {
        let (prepared, swap_asset, policy_asset, keys, preimage, _) =
            prepared_lusdt_claim_with_client(payment_blinding_key);
        (prepared, swap_asset, policy_asset, keys, preimage)
    }

    fn prepared_lusdt_claim_with_client(
        payment_blinding_key: Option<elements::secp256k1_zkp::PublicKey>,
    ) -> (
        PreparedLiquidSpend,
        elements::AssetId,
        elements::AssetId,
        Keypair,
        Preimage,
        Arc<PreparedClaimChain>,
    ) {
        let network = LiquidChain::LiquidRegtest;
        let policy_asset = network.bitcoin();
        let swap_asset = elements::AssetId::from_str(
            "1111111111111111111111111111111111111111111111111111111111111111",
        )
        .unwrap();
        let secp = bitcoin::secp256k1::Secp256k1::new();
        let keys = Keypair::new(&secp, &mut OsRng);
        let sender_keys = Keypair::new(&secp, &mut OsRng);
        let preimage = Preimage::random();
        let script = LiquidSwapScript {
            swap_type: SwapType::ReverseSubmarine,
            side: None,
            funding_addrs: None,
            hashlock: preimage.hash160,
            receiver_pubkey: PublicKey::new(keys.public_key()),
            locktime: LockTime::from_height(200).unwrap(),
            sender_pubkey: PublicKey::new(sender_keys.public_key()),
            blinding_key: None,
            asset_context: Some(LiquidAssetContext {
                swap_asset,
                policy_asset,
            }),
            expected_amount: 42,
        };
        let output_address = script.to_address(network).unwrap().to_unconfidential();
        let output_address = payment_blinding_key
            .map(|key| output_address.to_confidential(key))
            .unwrap_or(output_address);
        let outpoint = OutPoint::new(elements::Txid::from_byte_array([0; 32]), 0);
        let funding_utxo = explicit_output(Script::new(), swap_asset, 42);
        let client = Arc::new(PreparedClaimChain::claimable());
        let prepared = PreparedLiquidSpend::new_claim(
            script,
            &output_address.to_string(),
            (outpoint, funding_utxo),
            BlockHash::from_byte_array([0; 32]),
            1_000,
            client.clone(),
            ClaimPolicy::default(),
        )
        .unwrap();
        (prepared, swap_asset, policy_asset, keys, preimage, client)
    }

    fn fund_explicit_pset(
        prepared: &PreparedLiquidSpend,
        policy_asset: elements::AssetId,
        fee: u64,
    ) -> PartiallySignedTransaction {
        let mut pset = PartiallySignedTransaction::from_str(&prepared.template().pset).unwrap();
        let wallet_outpoint = OutPoint::new(
            elements::Txid::from_str(
                "2222222222222222222222222222222222222222222222222222222222222222",
            )
            .unwrap(),
            1,
        );
        let mut wallet_input = PsetInput::from_prevout(wallet_outpoint);
        wallet_input.sequence = Some(Sequence::ZERO);
        wallet_input.witness_utxo = Some(explicit_output(Script::new(), policy_asset, 10_000));
        wallet_input.asset = Some(policy_asset);
        wallet_input.amount = Some(10_000);
        wallet_input.final_script_witness = Some(vec![vec![1u8]].into());
        // Insert before the HTLC input to exercise the real, non-zero swap index.
        pset.insert_input(wallet_input, 0);
        pset.add_output(PsetOutput::new_explicit(
            Script::from(vec![0x51]),
            10_000 - fee,
            policy_asset,
            None,
        ));
        pset.add_output(PsetOutput::new_explicit(
            Script::new(),
            fee,
            policy_asset,
            None,
        ));
        pset
    }

    fn explicit_payment_secrets(swap_asset: elements::AssetId) -> LiquidOutputSecrets {
        LiquidOutputSecrets {
            asset_id: swap_asset.to_string(),
            value: 42,
            asset_blinding_factor: AssetBlindingFactor::zero().to_string(),
            value_blinding_factor: ValueBlindingFactor::zero().to_string(),
        }
    }

    fn prepared_lusdt_refund() -> (
        PreparedLiquidSpend,
        elements::AssetId,
        elements::AssetId,
        Keypair,
    ) {
        prepared_lusdt_refund_of(42).unwrap()
    }

    /// A refund of a lockup that holds `locked` of a swap expecting 42.
    fn prepared_lusdt_refund_of(
        locked: u64,
    ) -> Result<
        (
            PreparedLiquidSpend,
            elements::AssetId,
            elements::AssetId,
            Keypair,
        ),
        Error,
    > {
        let network = LiquidChain::LiquidRegtest;
        let policy_asset = network.bitcoin();
        let swap_asset = elements::AssetId::from_str(
            "1111111111111111111111111111111111111111111111111111111111111111",
        )
        .unwrap();
        let secp = bitcoin::secp256k1::Secp256k1::new();
        let receiver_keys = Keypair::new(&secp, &mut OsRng);
        let keys = Keypair::new(&secp, &mut OsRng);
        let script = LiquidSwapScript {
            swap_type: SwapType::Submarine,
            side: None,
            funding_addrs: None,
            hashlock: Preimage::random().hash160,
            receiver_pubkey: PublicKey::new(receiver_keys.public_key()),
            locktime: LockTime::from_height(200).unwrap(),
            sender_pubkey: PublicKey::new(keys.public_key()),
            blinding_key: None,
            asset_context: Some(LiquidAssetContext {
                swap_asset,
                policy_asset,
            }),
            expected_amount: 42,
        };
        let output_address = script.to_address(network).unwrap().to_unconfidential();
        let prepared = PreparedLiquidSpend::new(
            SwapTxKind::Refund,
            script,
            &output_address.to_string(),
            OutPoint::new(elements::Txid::from_byte_array([0; 32]), 0),
            explicit_output(Script::new(), swap_asset, locked),
            BlockHash::from_byte_array([0; 32]),
            1_000,
        )?;
        Ok((prepared, swap_asset, policy_asset, keys))
    }

    #[macros::test_all]
    fn caller_funded_refund_returns_the_amount_the_lockup_holds() {
        for locked in [21, 63] {
            let (prepared, swap_asset, policy_asset, keys) =
                prepared_lusdt_refund_of(locked).unwrap();
            assert_eq!(prepared.template().amount, locked);
            let secrets = |value| LiquidOutputSecrets {
                value,
                ..explicit_payment_secrets(swap_asset)
            };

            let pset = fund_explicit_pset(&prepared, policy_asset, 100);
            let tx = prepared
                .finalize_refund(
                    FundedLiquidPset {
                        pset: pset.to_string(),
                        payment_output_secrets: secrets(locked),
                    },
                    &keys,
                )
                .unwrap();
            assert_eq!(tx.output[0].value, Value::Explicit(locked));

            // A funded PSET that pays the quoted amount instead is refused.
            let mut quoted = fund_explicit_pset(&prepared, policy_asset, 100);
            quoted.outputs_mut()[0].amount = Some(42);
            assert!(prepared
                .finalize_refund(
                    FundedLiquidPset {
                        pset: quoted.to_string(),
                        payment_output_secrets: secrets(42),
                    },
                    &keys,
                )
                .is_err());
        }
        assert!(prepared_lusdt_refund_of(0)
            .unwrap_err()
            .to_string()
            .contains("Liquid swap amount mismatch"));
    }

    #[macros::async_test_all]
    async fn caller_funded_pset_signs_real_swap_index_and_preserves_wallet_witness() {
        let (prepared, swap_asset, policy_asset, keys, preimage) = prepared_lusdt_claim();
        assert_eq!(prepared.template().max_fee, 1_000);
        let pset = fund_explicit_pset(&prepared, policy_asset, 100);
        let funded = FundedLiquidPset {
            pset: pset.to_string(),
            payment_output_secrets: explicit_payment_secrets(swap_asset),
        };
        let retry = prepared.clone();
        let tx = prepared
            .finalize_claim(funded, &keys, &preimage)
            .await
            .unwrap();

        assert_eq!(tx.input.len(), 2);
        assert_eq!(tx.input[0].witness.script_witness, vec![vec![1]]);
        assert_eq!(tx.input[1].previous_output, prepared.funding_outpoint);
        assert_eq!(tx.input[1].witness.script_witness.len(), 4);
        assert_eq!(tx.output[0].value, Value::Explicit(42));

        let retry_pset = fund_explicit_pset(&retry, policy_asset, 100);
        let error = retry
            .finalize_claim(
                FundedLiquidPset {
                    pset: retry_pset.to_string(),
                    payment_output_secrets: explicit_payment_secrets(swap_asset),
                },
                &keys,
                &preimage,
            )
            .await
            .unwrap_err();
        assert!(error.message().contains("already been finalized"));
    }

    #[macros::async_test_all]
    async fn caller_funded_claim_revalidates_chain_state_at_finalization() {
        let (prepared, swap_asset, policy_asset, keys, preimage, client) =
            prepared_lusdt_claim_with_client(None);

        client.set_spend(crate::network::OutputSpend::SpentUnconfirmed);
        let conflicting = fund_explicit_pset(&prepared, policy_asset, 100);
        let error = prepared
            .finalize_claim(
                FundedLiquidPset {
                    pset: conflicting.to_string(),
                    payment_output_secrets: explicit_payment_secrets(swap_asset),
                },
                &keys,
                &preimage,
            )
            .await
            .unwrap_err();
        assert!(error.message().contains("conflicting spend"));

        client.set_spend(crate::network::OutputSpend::Unspent);
        client.set_tip(140);
        let near_timeout = fund_explicit_pset(&prepared, policy_asset, 100);
        let error = prepared
            .finalize_claim(
                FundedLiquidPset {
                    pset: near_timeout.to_string(),
                    payment_output_secrets: explicit_payment_secrets(swap_asset),
                },
                &keys,
                &preimage,
            )
            .await
            .unwrap_err();
        assert!(error.message().contains("Too close to the swap timeout"));

        let queries = client.queries.lock().unwrap();
        assert_eq!(queries.len(), 2);
        assert!(queries.iter().all(|(outpoint, script_pubkey)| {
            *outpoint == prepared.funding_outpoint
                && *script_pubkey == prepared.funding_utxo.script_pubkey
        }));
    }

    #[macros::test_all]
    fn caller_funded_refund_pins_timeout_and_adds_only_refund_witness() {
        let (prepared, swap_asset, policy_asset, keys) = prepared_lusdt_refund();
        let pset = fund_explicit_pset(&prepared, policy_asset, 100);
        let tx = prepared
            .finalize_refund(
                FundedLiquidPset {
                    pset: pset.to_string(),
                    payment_output_secrets: explicit_payment_secrets(swap_asset),
                },
                &keys,
            )
            .unwrap();
        assert_eq!(tx.lock_time, LockTime::from_height(200).unwrap());
        assert_eq!(tx.input[0].witness.script_witness, vec![vec![1]]);
        assert_eq!(tx.input[1].witness.script_witness.len(), 3);

        let mut changed = fund_explicit_pset(&prepared, policy_asset, 100);
        changed.global.tx_data.fallback_locktime = Some(LockTime::ZERO);
        assert!(prepared
            .finalize_refund(
                FundedLiquidPset {
                    pset: changed.to_string(),
                    payment_output_secrets: explicit_payment_secrets(swap_asset),
                },
                &keys,
            )
            .unwrap_err()
            .message()
            .contains("locktime"));
    }

    #[macros::async_test_all]
    async fn caller_funded_pset_requires_policy_fee_input_with_typed_error() {
        let (prepared, swap_asset, _, keys, preimage) = prepared_lusdt_claim();
        let mut pset = PartiallySignedTransaction::from_str(&prepared.template().pset).unwrap();
        pset.add_output(PsetOutput::new_explicit(
            Script::new(),
            1,
            prepared.asset_context.policy_asset,
            None,
        ));
        let error = prepared
            .finalize_claim(
                FundedLiquidPset {
                    pset: pset.to_string(),
                    payment_output_secrets: explicit_payment_secrets(swap_asset),
                },
                &keys,
                &preimage,
            )
            .await
            .unwrap_err();
        assert!(matches!(error, Error::LiquidFeeAssetRequired));
        assert_eq!(error.name(), "liquid_fee_asset_required");
    }

    #[macros::async_test_all]
    async fn caller_funded_pset_rejects_fee_cap_lusdt_skim_and_duplicate_input() {
        let (prepared, swap_asset, policy_asset, keys, preimage) = prepared_lusdt_claim();

        let over_cap = fund_explicit_pset(&prepared, policy_asset, 1_001);
        assert!(prepared
            .finalize_claim(
                FundedLiquidPset {
                    pset: over_cap.to_string(),
                    payment_output_secrets: explicit_payment_secrets(swap_asset),
                },
                &keys,
                &preimage,
            )
            .await
            .unwrap_err()
            .message()
            .contains("exceeds pinned cap"));

        let mut skim = fund_explicit_pset(&prepared, policy_asset, 100);
        skim.outputs_mut()[0].amount = Some(41);
        assert!(prepared
            .finalize_claim(
                FundedLiquidPset {
                    pset: skim.to_string(),
                    payment_output_secrets: explicit_payment_secrets(swap_asset),
                },
                &keys,
                &preimage,
            )
            .await
            .is_err());

        let mut duplicate = fund_explicit_pset(&prepared, policy_asset, 100);
        let cloned = duplicate.inputs()[0].clone();
        duplicate.add_input(cloned);
        assert!(prepared
            .finalize_claim(
                FundedLiquidPset {
                    pset: duplicate.to_string(),
                    payment_output_secrets: explicit_payment_secrets(swap_asset),
                },
                &keys,
                &preimage,
            )
            .await
            .unwrap_err()
            .message()
            .contains("duplicate inputs"));
    }

    #[macros::async_test_all]
    async fn caller_funded_pset_rejects_confidentiality_prevout_and_relay_tampering() {
        let (prepared, swap_asset, policy_asset, keys, preimage) = prepared_lusdt_claim();

        let mut unexpected_blinding = fund_explicit_pset(&prepared, policy_asset, 100);
        let secp = Secp256k1::new();
        let blinder = ZKKeyPair::new(&secp, &mut OsRng);
        unexpected_blinding.outputs_mut()[0].blinding_key =
            Some(PublicKey::new(blinder.public_key()));
        unexpected_blinding.outputs_mut()[0].blinder_index = Some(0);
        let error = prepared
            .finalize_claim(
                FundedLiquidPset {
                    pset: unexpected_blinding.to_string(),
                    payment_output_secrets: explicit_payment_secrets(swap_asset),
                },
                &keys,
                &preimage,
            )
            .await
            .unwrap_err();
        assert!(error.message().contains("payment blinding key"));

        let mut inconsistent_prevout = fund_explicit_pset(&prepared, policy_asset, 100);
        inconsistent_prevout.inputs_mut()[0].non_witness_utxo = Some(Transaction {
            version: 2,
            lock_time: LockTime::ZERO,
            input: vec![],
            output: vec![],
        });
        let error = prepared
            .finalize_claim(
                FundedLiquidPset {
                    pset: inconsistent_prevout.to_string(),
                    payment_output_secrets: explicit_payment_secrets(swap_asset),
                },
                &keys,
                &preimage,
            )
            .await
            .unwrap_err();
        assert!(error.message().contains("non_witness_utxo"));

        let below_relay = fund_explicit_pset(&prepared, policy_asset, 1);
        let error = prepared
            .finalize_claim(
                FundedLiquidPset {
                    pset: below_relay.to_string(),
                    payment_output_secrets: explicit_payment_secrets(swap_asset),
                },
                &keys,
                &preimage,
            )
            .await
            .unwrap_err();
        assert!(error.message().contains("minimum relay fee"));

        let payment_blinder = ZKKeyPair::new(&secp, &mut OsRng);
        let (confidential, swap_asset, policy_asset, keys, preimage) =
            prepared_lusdt_claim_for(Some(payment_blinder.public_key()));
        let mut downgraded = fund_explicit_pset(&confidential, policy_asset, 100);
        downgraded.outputs_mut()[0].blinding_key = None;
        downgraded.outputs_mut()[0].blinder_index = None;
        let error = confidential
            .finalize_claim(
                FundedLiquidPset {
                    pset: downgraded.to_string(),
                    payment_output_secrets: explicit_payment_secrets(swap_asset),
                },
                &keys,
                &preimage,
            )
            .await
            .unwrap_err();
        assert!(error.message().contains("payment blinding key"));
    }

    #[macros::test_all]
    fn confidential_wallet_metadata_proofs_bind_asset_and_amount() {
        use elements::{RangeProof, SurjectionProof};

        let secp = Secp256k1::new();
        let policy_asset = LiquidChain::LiquidRegtest.bitcoin();
        let value = 10;
        let abf = AssetBlindingFactor::new(&mut OsRng);
        let vbf = ValueBlindingFactor::new(&mut OsRng);
        let Asset::Confidential(asset_commit) = Asset::new_confidential(&secp, policy_asset, abf)
        else {
            unreachable!()
        };
        let Value::Confidential(value_commit) =
            Value::new_confidential_from_assetid(&secp, value, policy_asset, vbf, abf)
        else {
            unreachable!()
        };
        let mut input = PsetInput::from_prevout(OutPoint::default());
        input.asset = Some(policy_asset);
        input.amount = Some(value);
        input.blind_asset_proof =
            Some(SurjectionProof::blind_asset_proof(&mut OsRng, &secp, policy_asset, abf).unwrap());
        input.blind_value_proof = Some(
            RangeProof::blind_value_proof(
                &mut OsRng,
                &secp,
                value,
                value_commit,
                asset_commit,
                vbf,
            )
            .unwrap(),
        );
        let witness_utxo = TxOut {
            asset: Asset::Confidential(asset_commit),
            value: Value::Confidential(value_commit),
            nonce: elements::confidential::Nonce::Null,
            script_pubkey: Script::new(),
            witness: TxOutWitness::default(),
        };

        assert_eq!(
            verify_input_metadata(&secp, &input, &witness_utxo, 1).unwrap(),
            (policy_asset, value)
        );
        input.amount = Some(value - 1);
        assert!(verify_input_metadata(&secp, &input, &witness_utxo, 1).is_err());
    }

    #[macros::test_all]
    fn template_says_when_the_payment_output_must_be_blinded() {
        // The only warning a wallet gets before it funds. Without it the first
        // sign is a finalization error, by which time a reverse swap's invoice
        // is paid and a fee UTXO has been spent into existence.
        let secp = Secp256k1::new();
        let payment_blinder = ZKKeyPair::new(&secp, &mut OsRng);
        let (confidential, ..) = prepared_lusdt_claim_for(Some(payment_blinder.public_key()));
        assert!(confidential.template().payment_requires_blinding);

        let (unconfidential, ..) = prepared_lusdt_claim();
        assert!(!unconfidential.template().payment_requires_blinding);
    }

    #[macros::async_test_all]
    async fn caller_funded_pset_accepts_proven_confidential_input_payout_and_change() {
        use elements::{RangeProof, SurjectionProof};

        let secp = Secp256k1::new();
        let payment_blinder = ZKKeyPair::new(&secp, &mut OsRng);
        let (prepared, swap_asset, policy_asset, keys, preimage) =
            prepared_lusdt_claim_for(Some(payment_blinder.public_key()));
        let mut pset = PartiallySignedTransaction::from_str(&prepared.template().pset).unwrap();

        let wallet_abf = AssetBlindingFactor::new(&mut OsRng);
        let wallet_vbf = ValueBlindingFactor::new(&mut OsRng);
        let Asset::Confidential(wallet_asset_commit) =
            Asset::new_confidential(&secp, policy_asset, wallet_abf)
        else {
            unreachable!()
        };
        let Value::Confidential(wallet_value_commit) = Value::new_confidential_from_assetid(
            &secp,
            1_000,
            policy_asset,
            wallet_vbf,
            wallet_abf,
        ) else {
            unreachable!()
        };
        let mut wallet_input = PsetInput::from_prevout(OutPoint::new(
            elements::Txid::from_str(
                "2222222222222222222222222222222222222222222222222222222222222222",
            )
            .unwrap(),
            1,
        ));
        wallet_input.sequence = Some(Sequence::ZERO);
        wallet_input.witness_utxo = Some(TxOut {
            asset: Asset::Confidential(wallet_asset_commit),
            value: Value::Confidential(wallet_value_commit),
            nonce: elements::confidential::Nonce::Null,
            script_pubkey: Script::from(vec![0x51]),
            witness: TxOutWitness::default(),
        });
        wallet_input.asset = Some(policy_asset);
        wallet_input.amount = Some(1_000);
        wallet_input.blind_asset_proof = Some(
            SurjectionProof::blind_asset_proof(&mut OsRng, &secp, policy_asset, wallet_abf)
                .unwrap(),
        );
        wallet_input.blind_value_proof = Some(
            RangeProof::blind_value_proof(
                &mut OsRng,
                &secp,
                1_000,
                wallet_value_commit,
                wallet_asset_commit,
                wallet_vbf,
            )
            .unwrap(),
        );
        wallet_input.final_script_witness = Some(vec![vec![1u8]].into());
        pset.insert_input(wallet_input, 0);

        pset.outputs_mut()[0].blinding_key = Some(PublicKey::new(payment_blinder.public_key()));
        pset.outputs_mut()[0].blinder_index = Some(0);
        let change_blinder = ZKKeyPair::new(&secp, &mut OsRng);
        let mut change = PsetOutput::new_explicit(
            Script::from(vec![0x52]),
            900,
            policy_asset,
            Some(PublicKey::new(change_blinder.public_key())),
        );
        change.blinder_index = Some(0);
        pset.add_output(change);
        pset.add_output(PsetOutput::new_explicit(
            Script::new(),
            100,
            policy_asset,
            None,
        ));

        let mut input_secrets = std::collections::HashMap::new();
        input_secrets.insert(
            0,
            TxOutSecrets {
                asset: policy_asset,
                asset_bf: wallet_abf,
                value: 1_000,
                value_bf: wallet_vbf,
            },
        );
        input_secrets.insert(
            1,
            TxOutSecrets {
                asset: swap_asset,
                asset_bf: AssetBlindingFactor::zero(),
                value: 42,
                value_bf: ValueBlindingFactor::zero(),
            },
        );
        let output_secrets = pset.blind_last(&mut OsRng, &secp, &input_secrets).unwrap();
        let (payment_abf, payment_vbf, _) = output_secrets.values().next().unwrap();
        let tx = prepared
            .finalize_claim(
                FundedLiquidPset {
                    pset: pset.to_string(),
                    payment_output_secrets: LiquidOutputSecrets {
                        asset_id: swap_asset.to_string(),
                        value: 42,
                        asset_blinding_factor: payment_abf.to_string(),
                        value_blinding_factor: payment_vbf.to_string(),
                    },
                },
                &keys,
                &preimage,
            )
            .await
            .unwrap();
        assert!(tx.output[0].asset.is_confidential());
        assert!(tx.output[0].value.is_confidential());
        assert!(tx.output[1].asset.is_confidential());
        assert_eq!(tx.output[2].value, Value::Explicit(100));
    }

    /// A claim whose *lockup* is confidential: the branch that describes the
    /// swap input with `PSET_IN_EXPLICIT_ASSET`/`_VALUE` plus the blind proofs
    /// tying them to the prevout. The payout is confidential too, because a
    /// blinded input has to have a blinded output to balance against.
    fn prepared_confidential_lusdt_claim() -> (PreparedLiquidSpend, TxOutSecrets, Keypair, Preimage)
    {
        let network = LiquidChain::LiquidRegtest;
        let policy_asset = network.bitcoin();
        let swap_asset = elements::AssetId::from_str(
            "1111111111111111111111111111111111111111111111111111111111111111",
        )
        .unwrap();
        let secp = Secp256k1::new();
        let keys = Keypair::new(&bitcoin::secp256k1::Secp256k1::new(), &mut OsRng);
        let sender_keys = Keypair::new(&bitcoin::secp256k1::Secp256k1::new(), &mut OsRng);
        let preimage = Preimage::random();
        let lockup_blinder = ZKKeyPair::new(&secp, &mut OsRng);
        let script = LiquidSwapScript {
            swap_type: SwapType::ReverseSubmarine,
            side: None,
            funding_addrs: None,
            hashlock: preimage.hash160,
            receiver_pubkey: PublicKey::new(keys.public_key()),
            locktime: LockTime::from_height(200).unwrap(),
            sender_pubkey: PublicKey::new(sender_keys.public_key()),
            blinding_key: Some(lockup_blinder),
            asset_context: Some(LiquidAssetContext {
                swap_asset,
                policy_asset,
            }),
            expected_amount: 42,
        };
        let payment_blinder = ZKKeyPair::new(&secp, &mut OsRng);
        let output_address = script
            .to_address(network)
            .unwrap()
            .to_unconfidential()
            .to_confidential(payment_blinder.public_key());
        let funding_utxo = confidential_output(
            &secp,
            &mut OsRng,
            Script::new(),
            &lockup_blinder,
            swap_asset,
            42,
        );
        let lockup_secrets = funding_utxo
            .unblind(&secp, lockup_blinder.secret_key())
            .unwrap();
        let prepared = PreparedLiquidSpend::new_claim(
            script,
            &output_address.to_string(),
            (
                OutPoint::new(elements::Txid::from_byte_array([0; 32]), 0),
                funding_utxo,
            ),
            BlockHash::from_byte_array([0; 32]),
            1_000,
            Arc::new(PreparedClaimChain::claimable()),
            ClaimPolicy::default(),
        )
        .unwrap();
        (prepared, lockup_secrets, keys, preimage)
    }

    /// Fund a confidential-lockup template the way a blinding wallet would: an
    /// explicit L-BTC input for the fee, a blinded payout and change, and the
    /// explicit fee output. The swap input lands at index 1.
    fn fund_confidential_pset(
        prepared: &PreparedLiquidSpend,
        lockup_secrets: &TxOutSecrets,
        fee: u64,
    ) -> (PartiallySignedTransaction, LiquidOutputSecrets) {
        let secp = Secp256k1::new();
        let policy_asset = prepared.asset_context.policy_asset;
        let mut pset = PartiallySignedTransaction::from_str(&prepared.template().pset).unwrap();

        let mut wallet_input = PsetInput::from_prevout(OutPoint::new(
            elements::Txid::from_str(
                "2222222222222222222222222222222222222222222222222222222222222222",
            )
            .unwrap(),
            1,
        ));
        wallet_input.sequence = Some(Sequence::ZERO);
        wallet_input.witness_utxo = Some(explicit_output(Script::new(), policy_asset, 1_000));
        wallet_input.asset = Some(policy_asset);
        wallet_input.amount = Some(1_000);
        wallet_input.final_script_witness = Some(vec![vec![1u8]].into());
        pset.insert_input(wallet_input, 0);

        pset.outputs_mut()[0].blinder_index = Some(0);
        let change_blinder = ZKKeyPair::new(&secp, &mut OsRng);
        let mut change = PsetOutput::new_explicit(
            Script::from(vec![0x52]),
            1_000 - fee,
            policy_asset,
            Some(PublicKey::new(change_blinder.public_key())),
        );
        change.blinder_index = Some(0);
        pset.add_output(change);
        pset.add_output(PsetOutput::new_explicit(
            Script::new(),
            fee,
            policy_asset,
            None,
        ));

        let mut input_secrets = std::collections::HashMap::new();
        input_secrets.insert(
            0,
            TxOutSecrets {
                asset: policy_asset,
                asset_bf: AssetBlindingFactor::zero(),
                value: 1_000,
                value_bf: ValueBlindingFactor::zero(),
            },
        );
        input_secrets.insert(1, *lockup_secrets);
        let output_secrets = pset.blind_last(&mut OsRng, &secp, &input_secrets).unwrap();
        // The payout is output 0, so it is the first blinded one.
        let (payment_abf, payment_vbf, _) = output_secrets.values().next().unwrap();
        (
            pset,
            LiquidOutputSecrets {
                asset_id: prepared.asset_context.swap_asset.to_string(),
                value: 42,
                asset_blinding_factor: payment_abf.to_string(),
                value_blinding_factor: payment_vbf.to_string(),
            },
        )
    }

    /// The blind proofs describing a confidential lockup must survive the trip
    /// through the funding wallet.
    ///
    /// The explicit asset and amount come back on their own, so every other
    /// check on the swap input still passes once a wallet drops a proof — and
    /// what it handed back is a PSET no Elements parser will accept, the same
    /// failure class as an unpaired explicit field, found at broadcast instead
    /// of here.
    #[macros::async_test_all]
    async fn caller_funded_pset_rechecks_the_confidential_lockup_blind_proofs() {
        let (prepared, lockup_secrets, keys, preimage) = prepared_confidential_lusdt_claim();

        let (intact, payment_secrets) = fund_confidential_pset(&prepared, &lockup_secrets, 100);
        let (mut no_asset_proof, _) = fund_confidential_pset(&prepared, &lockup_secrets, 100);
        no_asset_proof.inputs_mut()[1].blind_asset_proof = None;
        let error = prepared
            .finalize_claim(
                FundedLiquidPset {
                    pset: no_asset_proof.to_string(),
                    payment_output_secrets: payment_secrets.clone(),
                },
                &keys,
                &preimage,
            )
            .await
            .unwrap_err();
        assert!(error.message().contains("missing blind asset proof"));

        let (mut no_value_proof, _) = fund_confidential_pset(&prepared, &lockup_secrets, 100);
        no_value_proof.inputs_mut()[1].blind_value_proof = None;
        let error = prepared
            .finalize_claim(
                FundedLiquidPset {
                    pset: no_value_proof.to_string(),
                    payment_output_secrets: payment_secrets.clone(),
                },
                &keys,
                &preimage,
            )
            .await
            .unwrap_err();
        assert!(error.message().contains("missing blind value proof"));

        // A proof that is present but proves something else fails too: the
        // asset it commits to is the fee asset, not the swap asset.
        let (mut wrong_asset_proof, _) = fund_confidential_pset(&prepared, &lockup_secrets, 100);
        wrong_asset_proof.inputs_mut()[1].blind_asset_proof = Some(
            SurjectionProof::blind_asset_proof(
                &mut OsRng,
                &Secp256k1::new(),
                prepared.asset_context.policy_asset,
                lockup_secrets.asset_bf,
            )
            .unwrap(),
        );
        let error = prepared
            .finalize_claim(
                FundedLiquidPset {
                    pset: wrong_asset_proof.to_string(),
                    payment_output_secrets: payment_secrets.clone(),
                },
                &keys,
                &preimage,
            )
            .await
            .unwrap_err();
        assert!(error.message().contains("blind proofs do not match"));

        // Intact, a confidential lockup claims like any other.
        let tx = prepared
            .finalize_claim(
                FundedLiquidPset {
                    pset: intact.to_string(),
                    payment_output_secrets: payment_secrets,
                },
                &keys,
                &preimage,
            )
            .await
            .unwrap();
        assert_eq!(tx.input[1].previous_output, prepared.funding_outpoint);
        assert_eq!(tx.input[1].witness.script_witness.len(), 4);
    }

    #[macros::test_all]
    fn test_tx_size() {
        // From https://github.com/ElementsProject/ELIPs/blob/main/elip-0200.mediawiki#test-vectors
        let tx: Transaction = elements::encode::deserialize(&hex::decode("0200000001017b85545c658d507ff56f315c77f910dd19cc9ceb7d5e1e4d3a3f8be4a91fe7440000000000fdffffff020bb6478c61c8f5f024ded219c967314685257f0ded894eaf626a00843a6ab80412091ee78237e38fb36c8be564ecd76e65f743065522f38f838367680ed7287b459103aabd97d4c8f3eac9555edfd2a709370b802335da478b6578501f72a4d100482716001455f4f701eec6059f956a40335e317a96a5e87ab5016d521c38ec1ea15734ae22b7c46064412829c0d0579f0a713d1c04ede979026f01000000000000000e00000000000000000347304402205d62bc013832eb6a631fe0285c49b7e27846e03189a245bec8f86346382282a702206c6e839b4b1d79d74662e432b724671402a6cfa2287911677c7061a3a32abe34012042c6504afda18a302bbf935f1dc646f71872a9a2fb5ed9e0cffb64588fd0d0a865a9141243397ee5e188bdcd17c9529c1382c7f8bc0fe987632102a3cd0d865794542994737e776dc3827a046c02ea2693f1d1f64315b3557bbb8b670395f72bb17521034a2e0343a515cf7d4a583d05bec3ee9fc16758cae791c10064fa92d65672d1fe68ac004301000177ce2a14a4f9e556fc846219827e1bc584caf9ef35e761dbf1f961a89b8285bde8fbe242c6984dd28719a792cd2e63535287db9a3b1fc4e4c5ae28cc5e8973d0fd4e10603300000000000000014cf45a01f0036bec883cdd4d5d8de1d7b3f2ec125733ce2e123ef3ff0085c50fd1b8cd3101c24fd8fff0bab803cda813aad9645ca6714ce768da75da09b58851585551c425e729d6faf4186a6659ea107f4ef35cc458dae565f1337af46cde218563eb3a756dc5d532717cc775fc0d04fbf4492070eb3cd9943a12fd07939d69a71090871e1ddf8fe716e2bc3f3364783cdb1d6a704325ca6c4334171563ae7bfcc9766ab848a65f47973753b2758b4404f17e54527080cfb980d1227f70cc0e77212d06aea909c7f2ac38f4a75c387464f8b70e33061f017a6fbbccf0673d08aebae2a1ce6cf9dd8c98791b1f4d653788b2ed6dd65cf9795eac568744e386d68c89d973ca079298f8d292b6bee71fad94a0f83aaf070ccfeb6c6de20baf8c6f1083dcdd539fae6ed74832100ea7c07296c0af2201523c3abf8b784ca8a235556d5bae668f17d9a353fd49dbae623ca44830a8fc4963419e49a9dc99bf87ea0414be3b43a6eab8ce54695d66887b261c08252a501d0c78d30be1ae3fc10f557f4d228ef38da496b22c5fa79d92e2c190b9d31f286dc0e3c8489fcb8e0603f8b93a6eb1ec726a7e0015e70407da186d85b290b054747276a8928443e1108cb67738d156787d20553c39fa0449f95addbf42170fdab8107d1f93fcd841964b6e6c4c140d0c4ed1463835e603f5012a4aafd5b038ceb9b4a5b7e2688cfd8c4f2bfafaf0bb5bb1aa7a7f13bd47ff3da57c4c88b741fd9ff97abc23d4047f690d59c4c67494f47125fe0f626ad409a92d72907ad0b1762b5271f474fa552d9139fcb1103db24f7a29726a5e41a6dbc43590c14a62eb1b2aa0f160134c42c6c87c696e7c42546bb72f9f531729555d01c529570553aeec70709c3a4f9aacf810d5018f776af48b93eff8e120242105c06a32e64bfc825fde488c99d5845adba2cf349717f64e488852cca73cc5813b7872f7e89d24b4bfafdf75faa368375d5bfdd8b8a7ad641703cbff131616c77e79d8f78c5fe63810781db44fb1fa5cc9387cf0de6807d1a3d5e3d8f9ec7418bbb1d4e10b1fcdb300abd8625b4e24842f1f4c4e567fe9f8c6e9d314757d4568889bccc740fb36f0270804cc11c0044093ab9586ed034cd1eb70bacdedd573750794f0286dfb91c91308e507147ea8e8534c655b931f4e68543e93c57cf2f2159e021739943e40c0dbc8a68193218d40d71e0956b00b4a01fa9c06e67ea55e0213fab48a8dfcf3a047e8c438e7c94fc195026cec82ad532e2aa5970a9fe6c03d9088d0ab45e0b9c7bf9597bd2db93ef7d7f139c291f59e03cda1a5f9a793eb7ec6d50fa9482b712500b5e5a780319769836f7053e3c5a3276a7d65467578a7fbf9079fb5c6bb1b0558acbf3cd896644d42a7b0fd87b12b571b3d8122b1c254750bf9b097d0ec5ed31f9af7db9571f706f5909f0ef2fdcdb255a0795f5c28b70fd1d25b74eb2524ae8f47756875ff439a2b2769adc844312c4ac7bde16b561e62ee3069d25718bf6c2e11ffbb83c863a51c52ff4ead581dd6b1ff0913905163683b97ecbad003a1c71469050eed5ad79e9bb44179b90b8e6b0e6a61a0ed4e919cb96c2615b61cf93905adc3e6e2a127bd661f05e928a45bc1c0599c41450dea0182043b977fcfcf3620f765d3aab13cbe684028dc78a4bd02324427379735934ab4cb821623f49e3af05391c1b7acfe8be33c9201efeded50838ff216d6744d61e8d1d600260c8f7275a46764ac9392132f0b3661e5e92e9daa87b9329d9c89353f40a130bcf8611cce25335f9f1c1208ae1bdc47d96c3f83170a7d27367a043debdfd0e43776d330d1f7a806b32c4363d1dca14715dae4f4d1c99a92673954094e61387080353974097adfde15de4009caa28d42703fdb56fcdac47bd9c5e3bad2fbf90b4a3fab4d89a9933e445ba85f759cc149101f5045a6f3a6d741424318249d96277cea3dc0c4814763d727c72a1867618ac05e5ff103b985cc6f78829bae92794680a51c4b7f7f8b88e39ddd4471890914594f3f03ae668d501732ea77b3eb1fb38b5ad9efdac8775e0995c60a3949e84d2298ea3463aaa16d5ff633da654463e90004915ccc19663c87e006fcd05e904b85b71428d79913e3afdecb7ad51a66f7dcb738d028b62b307025d524320dbe064330da5cbd70467635cf492197c7be3513363b4000bf176827011b2894d33dc9d806b2526a6e91cc1cf0582c5330484b8d48be4855c1859a5b20cab6d08d95b42b57fc709dcb637ba9c6e70b72c473af88ebe8723fe94a0d5ee5d483f19c3b2aade19bafed774b786c0d24383fe0f71c085655f4bd78cb36da83b5429576576c0718b4549efe5b8f602c543c3a8e3d86f19b70d6be1fb39b7cbbac6fcf6d80d69c00ed44dbed1b8555593bd6dcf9ddd519f9325f6faa146d4b631cc6ee418ef9d07a0036fb26a792e7733ec0b58d9f0ebba9ea9493fa026bab62f70381e534c8c3b349be651e9fd5d472b3cbf8f7e912b7030a1992df35e17f4c5aa54f1632464a7c3b0dd133da8d436205bf45d8ded924e35b366803ee52a3d1c85d9f4f976785270dafb63d2cd5052328ed2e5381e9a6e9d8409675c2a9a43c74b07e8a3df8043b2b6d42832cabfcd495b8b30727346990fbc79e436d7ba4d7035603ab98532c5497ef493511e498b1b9c5ff413e919ab6f3cd6acc472f6a39ad0a8c9677ac9a5380a6bebbaaf13a114d097efbf140acad7edecc758bb070fa0b88bb0646d3bed911414a3f10b12bf8372d66f4525f9a8a66d7bf2b5d364119a687e5f416511c27659cf70969863ed7f80e80a4f2e55bf25721e1ab415305b66bfc25b9630a265b553d3e806807f23ec1e2a5f657dbd73a4a36e95e6616faa6aefc5143ca29b0e4bc9eb1042d99c74115d96a2eec5e7fb8c3f598d4df8fa8953e96689651a705dd3f385cd27e0173baca570ce53001cdb002e4476e6af47b9a891f84f7c1c472cce3cd4a70a40c298819f6d75e6adac193798c740c9f5f57fee4df5d140cce8ee4152c17784899003dc000cd2e7c7f23e74da085b254e0843d97d147e44ab3ba12e308925fc6ab0460c7ceb107b0900cef5ff939bc3fe5640f0bb11597c561be275fc8b5b85f5e38a3c12ea26b5b7b32e407685db70d16a3ce51043d4009a647fd3656a54adcbd4d1baa6d89881973fe32faf071123de1712e85db628bdd987566b362845d0c5f818547ec2d1f7c668cae44f0bec74c6663134dd0273c3363f31901903e4e976a447af96f6f521059fb6b892a0599cf7aae457df3aed72f1f55e145332c91430a2f8184bb917d317f8d9c4b6769b9a3a0ac5baea88b39b8f7662ecc16585e7166f61a948f48e6d30c2cfd82820cccdf5e722db2156bd848ea4d13c92544d1d9064414a305215a8271631ffebf08cdf0bcbbbd939f78eafec0d7238bdb90f211d6c44589187d1a501eef7d0b6118e028afcf76ffda95a43e2211206d9d50d34c3e33a6c991952ccd73e722802a14227692f037bba585e73cb9a6cd7556f9ec2158f197a51e3884afb8e59eaa8e7ac3568d88b27b2a5ab8cd72648193ff6068e4d481c58c117e2adda564d5a49f6b992ff6f938acb283e7baf704c71861d60b263f6c6684d7544878b7aca942af8b3a70ae0def309b68fac2aed2b11ba753d7b47f7369805e5b3b9b41d22196e2cc098ece59bdf5231b03fba8adae08fee227a582490b0db34c115620c72afb6fcb507397d1333ea19e7969b729bc2733e6546d2d9f3edb08f9c74201f9ed4e3fcb446cc3fd688b1345e97b32492c9173fa71df2772bd825506ddd6447e9f9e8ece0ffb860e1c755bcf2400deef094219795d4ee84acc34dedc9a3b3adf7fc81733bc511b8edcb54769400940b53471d8e82cb82d9967a97297bdd87f165968ea046291234da176efd20889aa4c07179df83cb500b40bdb96b0c27f2bfa57353268b776740432d29f1761fee77755c7b219def785a42b683e1f70240ec45cdf660e894d4fb541d0511547c9a2c503cf605d72ea7f2abaee4e8adc222a82f4b86c34ad8b25e2932df02f0090d2dbf8817c44659b1245d5579277ad406c538914f90dbaefdd110c5ca0d63a24706cd51096ec19f819c446c9fcb55b777ae633f0257dc4d1b293e6ef68ea7867d852058212a0a9ace9442422a638f73dfb14cc4354b6481ee6591037e7287e962037d963b38a7e4ec12b30e0f6e0ee4d8c30d288e99e22e43b4c795c51d66cc4225c5cab3685b1b3a6fd3a82dfc355634b347cc4f4e55413728fb67fb9f34d3f7e4ecce3254ea843ab361b0f652faa9e54470e3e414c1bb2593e36d88109c36dfab505a16c19152fe021de608c6b3d924c981231ea9cf1cf8c93e53f0df78033e81fdb578a45b7dc4f3f0f68feedc78ec7c347f91a0464bccd58aa2fc11016e88cbaddfb22112edad752792af12fa550be3e6f15d69a6a9d547ab5381b93c58c12753b8085d9e17ed1f2519cc5cb756e3777ea9f8e49a6141460f8f6ced8d12d13d950691479e1207ed35ab71554122beb215a0fb6b34b90784f4be6bd6fbf93daf9d3bc4640bc52a662e750ce361c12c1bfa2ca4e2c784cbf70c406587b2ebd69faa7a891aca63d600247ad7dde426c1ef4e3b22a072ff8eb69c1b1cb30c605112786546c48cf1c4821b5bc0d0bd44ba83b05656b6e19a3d1a76931d983dd39efcc64298e892858e847e99519c1fa25b1998839788c5852b94202d803639d69058604374f76769670a60269dbc0688cea2d9d8672212b93ca501fbf6f7dfefad058e4bd0e0da1cff41b2f408c980f29a49b03efa9e3edef091d7df7529b6b5e8f7d43d103681cd7c38d02a431b15d539e9a3cf44dc71621664e756ad6404ba185b5e20c82760c488fde4253fb52ab850484a082e7ca275f475012be9c8d16d6b4a2c9d863440d5e113d18bbf42f128462764a99ca90af4fde890aee138fe4cbb45658eacd9d38c8a1fb4499c043cc25af87e6a650f38149ab018cc49f50bbd085e2a0ba3eeecde5764f7997748a660593191977792d7176e4c2ff0113d67b9abe8fbc10f364c6fa68e52a455aa56ff15099c6efb6b5812972380d5b8e256b0feb1190835b7d076744c1b5b738c710a07a32676a15d96583e89e39eb4ff08cf02c6e2ad540c2b66299afe01bf2e50c81465a04d229a07c58ffd25a6cd9288110045526b376548d373273e6227d117d491020fd68e366ed697a0d30a5bdff25fa9a5800aa534a3669215dfa8f30960f142a8ae7ffcb654ca60aa7dc8a586670f9db37d05644ff5f934785c5433e605f3fbd0340e168511e209a0aedd8b18f3b948eb58051136d155f53b0e2e027361330e005f83f3a72dcc5d9161dd4b1e6abd16635dc0887dcc833a1fb59c10e0b8bea2536e7acd58d5e11179d13a24dc4292624c527266351b9a48893b956ffe545c8d2c1563805addef2a82134c9c686449d83471f22c1e14601895e854a5f854230e4fb4ed4f9a7ee22e83234be6c5bb19d200c16543468f186ae11cba84ae1aeda5136f7f5b380d02ddb9cbe2c5f5bb39138fa29b2ceb549d2e337eba10171fc237473351cf8e5989c193ef0100c75778ad0c05b64b614067c9a70680c818a566c4ba5e2991eedfe165199a55b0bef1333988f2add167e268db389c2d25bd85eedff9e6851e3df84c9e41128b5a76869c086fcf9275b1d51af02e4a92b66850785319dbf004a29594e32d12ca42da69fac69f886f963409ce1d4514d1ab9e915e071887e7f316b15014d083769afea374e0771f74f632db5ed7d7352546ed686e3ee161cd263dafc2acab74a67a5721f923f9b07c647c2a04f7d1c2f831d4319a60b16ed4c995e35ccbc291ff647a382976ba5a957547b0000").unwrap()).unwrap();

        assert_eq!(tx_size(&tx, false), 1333);
        assert_eq!(tx_size(&tx, true), 216);
    }

    use crate::util::secrets::Preimage;
    use bitcoin::key::rand::thread_rng;
    use elements::AddressParams;

    const FUNDING_SAT: u64 = 100_000;
    const FEE_SAT: u64 = 500;

    /// Build a LiquidSwapTx over a locally fabricated blinded funding utxo, so
    /// the confidential-transaction construction can be exercised without a
    /// chain backend. Returns the keypair that signs for the given tx kind.
    fn swap_tx_fixture(
        swap_type: SwapType,
        kind: SwapTxKind,
    ) -> (
        LiquidSwapTx,
        Keypair,
        Preimage,
        ZKKeyPair,
        elements::AssetId,
    ) {
        let secp = Secp256k1::new();
        let mut rng = OsRng;

        let preimage = Preimage::random();
        let recvr_keypair = Keypair::new(&secp, &mut thread_rng());
        let sender_keypair = Keypair::new(&secp, &mut thread_rng());
        let blinding_keypair = ZKKeyPair::new(&secp, &mut thread_rng());

        let swap_script = LiquidSwapScript {
            swap_type,
            side: None,
            funding_addrs: None,
            hashlock: preimage.hash160,
            receiver_pubkey: PublicKey {
                compressed: true,
                inner: recvr_keypair.public_key(),
            },
            locktime: elements::LockTime::from_height(200).unwrap(),
            sender_pubkey: PublicKey {
                compressed: true,
                inner: sender_keypair.public_key(),
            },
            blinding_key: Some(blinding_keypair),
            asset_context: None,
            expected_amount: FUNDING_SAT,
        };

        let funding_spk = swap_script
            .to_address(LiquidChain::Liquid)
            .unwrap()
            .script_pubkey();

        // Fabricate a blinded funding utxo paying the swap script, blinded to
        // the swap script's blinding key so create_claim can unblind it. It
        // carries the chain's policy asset, which UTXO selection requires.
        let asset_id = LiquidChain::Liquid.bitcoin();
        let in_abf = AssetBlindingFactor::new(&mut rng);
        let in_vbf = ValueBlindingFactor::new(&mut rng);
        let surjection_domain = TxOutSecrets {
            asset: asset_id,
            asset_bf: AssetBlindingFactor::zero(),
            value: FUNDING_SAT,
            value_bf: ValueBlindingFactor::zero(),
        };
        let (blinded_asset, surjection_proof) = Asset::Explicit(asset_id)
            .blind(&mut rng, &secp, in_abf, &[surjection_domain])
            .unwrap();
        let rp_msg = elements::RangeProofMessage::new(asset_id, in_abf);
        let (blinded_value, nonce, rangeproof) =
            elements::confidential::Value::Explicit(FUNDING_SAT)
                .blind(
                    &secp,
                    in_vbf,
                    blinding_keypair.public_key(),
                    SecretKey::new(&mut rng),
                    &funding_spk,
                    &rp_msg,
                )
                .unwrap();
        let funding_utxo = TxOut {
            script_pubkey: funding_spk,
            value: blinded_value,
            asset: blinded_asset,
            nonce,
            witness: TxOutWitness {
                surjection_proof,
                rangeproof,
            },
        };

        let (primary_address, primary_blinder) = confidential_address(&secp);

        let signing_keys = match kind {
            SwapTxKind::Claim => recvr_keypair,
            SwapTxKind::Refund => sender_keypair,
        };

        let swap_tx = LiquidSwapTx {
            kind,
            swap_script,
            output_address: primary_address,
            additional_outputs: Vec::new(),
            funding_outpoint: OutPoint::default(),
            funding_utxo,
            genesis_hash: BlockHash::from_byte_array([0; 32]),
        };

        (swap_tx, signing_keys, preimage, primary_blinder, asset_id)
    }

    fn claim_fixture() -> (
        LiquidSwapTx,
        Keypair,
        Preimage,
        ZKKeyPair,
        elements::AssetId,
    ) {
        swap_tx_fixture(SwapType::ReverseSubmarine, SwapTxKind::Claim)
    }

    fn confidential_address(
        secp: &Secp256k1<elements::secp256k1_zkp::All>,
    ) -> (Address, ZKKeyPair) {
        let spend_keypair = Keypair::new(secp, &mut thread_rng());
        let blinder_keypair = ZKKeyPair::new(secp, &mut thread_rng());
        let address = Address::p2wpkh(
            &PublicKey {
                compressed: true,
                inner: spend_keypair.public_key(),
            },
            Some(blinder_keypair.public_key()),
            &AddressParams::LIQUID,
        );
        (address, blinder_keypair)
    }

    #[macros::test_all]
    fn test_claim_single_output() {
        let (swap_tx, _keys, preimage, primary_blinder, asset_id) = claim_fixture();
        let secp = Secp256k1::new();

        let tx = swap_tx.create_claim(&preimage, FEE_SAT, false).unwrap();

        assert_eq!(tx.output.len(), 2);
        assert_eq!(tx.output[1].value.explicit().unwrap(), FEE_SAT);
        assert!(tx.output[1].is_fee());

        // The whole confidential transaction must balance and verify.
        tx.verify_tx_amt_proofs(&secp, std::slice::from_ref(&swap_tx.funding_utxo))
            .unwrap();

        let secrets = tx.output[0]
            .unblind(&secp, primary_blinder.secret_key())
            .unwrap();
        assert_eq!(secrets.value, FUNDING_SAT - FEE_SAT);
        assert_eq!(secrets.asset, asset_id);
    }

    #[macros::test_all]
    fn test_claim_with_additional_outputs() {
        let (swap_tx, _keys, preimage, primary_blinder, asset_id) = claim_fixture();
        let secp = Secp256k1::new();

        let (extra_address_1, extra_blinder_1) = confidential_address(&secp);
        let (extra_address_2, extra_blinder_2) = confidential_address(&secp);

        let swap_tx = swap_tx.with_additional_outputs(vec![
            (extra_address_1.clone(), 800),
            (extra_address_2.clone(), 1_200),
        ]);

        let tx = swap_tx.create_claim(&preimage, FEE_SAT, false).unwrap();

        // primary, two additional, fee
        assert_eq!(tx.output.len(), 4);
        assert!(tx.output[3].is_fee());
        assert_eq!(tx.output[3].value.explicit().unwrap(), FEE_SAT);

        // The whole confidential transaction must balance and verify.
        tx.verify_tx_amt_proofs(&secp, std::slice::from_ref(&swap_tx.funding_utxo))
            .unwrap();

        // Primary output keeps index 0 and receives the remainder.
        assert_eq!(
            tx.output[0].script_pubkey,
            swap_tx.output_address.script_pubkey()
        );
        let primary = tx.output[0]
            .unblind(&secp, primary_blinder.secret_key())
            .unwrap();
        assert_eq!(primary.value, FUNDING_SAT - FEE_SAT - 800 - 1_200);
        assert_eq!(primary.asset, asset_id);

        // Each additional output pays its fixed amount to its own address.
        assert_eq!(tx.output[1].script_pubkey, extra_address_1.script_pubkey());
        let extra_1 = tx.output[1]
            .unblind(&secp, extra_blinder_1.secret_key())
            .unwrap();
        assert_eq!(extra_1.value, 800);
        assert_eq!(extra_1.asset, asset_id);

        assert_eq!(tx.output[2].script_pubkey, extra_address_2.script_pubkey());
        let extra_2 = tx.output[2]
            .unblind(&secp, extra_blinder_2.secret_key())
            .unwrap();
        assert_eq!(extra_2.value, 1_200);
        assert_eq!(extra_2.asset, asset_id);
    }

    #[macros::test_all]
    fn test_refund_with_additional_outputs() {
        let (swap_tx, _keys, _, primary_blinder, asset_id) =
            swap_tx_fixture(SwapType::Submarine, SwapTxKind::Refund);
        let secp = Secp256k1::new();

        let (extra_address, extra_blinder) = confidential_address(&secp);
        let swap_tx = swap_tx.with_additional_outputs(vec![(extra_address.clone(), 700)]);

        let tx = swap_tx.create_refund(FEE_SAT, false).unwrap();

        // fee first, then primary and additional (refund output order)
        assert_eq!(tx.output.len(), 3);
        assert!(tx.output[0].is_fee());
        assert_eq!(tx.output[0].value.explicit().unwrap(), FEE_SAT);

        tx.verify_tx_amt_proofs(&secp, std::slice::from_ref(&swap_tx.funding_utxo))
            .unwrap();

        assert_eq!(
            tx.output[1].script_pubkey,
            swap_tx.output_address.script_pubkey()
        );
        let primary = tx.output[1]
            .unblind(&secp, primary_blinder.secret_key())
            .unwrap();
        assert_eq!(primary.value, FUNDING_SAT - FEE_SAT - 700);
        assert_eq!(primary.asset, asset_id);

        assert_eq!(tx.output[2].script_pubkey, extra_address.script_pubkey());
        let extra = tx.output[2]
            .unblind(&secp, extra_blinder.secret_key())
            .unwrap();
        assert_eq!(extra.value, 700);
    }

    #[macros::test_all]
    fn test_claim_additional_outputs_exceed_input() {
        let (swap_tx, _keys, preimage, _, _) = claim_fixture();
        let secp = Secp256k1::new();

        let (extra_address, _) = confidential_address(&secp);
        let swap_tx = swap_tx.with_additional_outputs(vec![(extra_address, FUNDING_SAT)]);

        let err = swap_tx.create_claim(&preimage, FEE_SAT, false).unwrap_err();
        assert!(err.message().contains("less than fees"));
    }

    #[macros::test_all]
    fn test_additional_output_validation() {
        let (swap_tx, _keys, preimage, ..) = claim_fixture();
        let secp = Secp256k1::new();

        // Zero amounts are rejected.
        let (extra_address, _) = confidential_address(&secp);
        let err = swap_tx
            .clone()
            .with_additional_outputs(vec![(extra_address, 0)])
            .create_claim(&preimage, FEE_SAT, false)
            .unwrap_err();
        assert!(err.message().contains("greater than zero"));

        // Unblinded addresses are rejected.
        let spend_keypair = Keypair::new(&secp, &mut thread_rng());
        let unblinded = Address::p2wpkh(
            &PublicKey {
                compressed: true,
                inner: spend_keypair.public_key(),
            },
            None,
            &AddressParams::LIQUID,
        );
        let err = swap_tx
            .with_additional_outputs(vec![(unblinded, 800)])
            .create_claim(&preimage, FEE_SAT, false)
            .unwrap_err();
        assert!(err.message().contains("must be confidential"));
    }

    #[macros::test_all]
    fn test_zero_primary_rejected_without_additional_outputs() {
        let (swap_tx, _keys, preimage, ..) = claim_fixture();

        // input == fee leaves a zero primary, which cannot be blinded.
        let err = swap_tx
            .create_claim(&preimage, FUNDING_SAT, false)
            .unwrap_err();
        assert!(err.message().contains("Primary output value is zero"));
    }

    #[macros::test_all]
    fn test_zero_primary_rejected_with_additional_outputs() {
        let (swap_tx, _keys, preimage, ..) = claim_fixture();
        let secp = Secp256k1::new();

        let (extra_address, _) = confidential_address(&secp);
        let err = swap_tx
            .with_additional_outputs(vec![(extra_address, FUNDING_SAT - FEE_SAT)])
            .create_claim(&preimage, FEE_SAT, false)
            .unwrap_err();
        assert!(err.message().contains("Primary output value is zero"));
    }

    #[macros::test_all]
    fn test_additional_output_one_satoshi_blinds_and_verifies() {
        let (swap_tx, _keys, preimage, primary_blinder, asset_id) = claim_fixture();
        let secp = Secp256k1::new();

        let (extra_address, extra_blinder) = confidential_address(&secp);
        let swap_tx = swap_tx.with_additional_outputs(vec![(extra_address.clone(), 1)]);

        let tx = swap_tx.create_claim(&preimage, FEE_SAT, false).unwrap();

        tx.verify_tx_amt_proofs(&secp, std::slice::from_ref(&swap_tx.funding_utxo))
            .unwrap();

        assert_eq!(tx.output[1].script_pubkey, extra_address.script_pubkey());
        let extra = tx.output[1]
            .unblind(&secp, extra_blinder.secret_key())
            .unwrap();
        assert_eq!(extra.value, 1);
        assert_eq!(extra.asset, asset_id);

        let primary = tx.output[0]
            .unblind(&secp, primary_blinder.secret_key())
            .unwrap();
        assert_eq!(primary.value, FUNDING_SAT - FEE_SAT - 1);
    }

    #[macros::test_all]
    fn test_additional_outputs_overflow() {
        let (swap_tx, _keys, preimage, ..) = claim_fixture();
        let secp = Secp256k1::new();

        let (extra_1, _) = confidential_address(&secp);
        let (extra_2, _) = confidential_address(&secp);
        let err = swap_tx
            .with_additional_outputs(vec![(extra_1, u64::MAX), (extra_2, 1)])
            .create_claim(&preimage, FEE_SAT, false)
            .unwrap_err();
        assert!(err.message().contains("overflow"));
    }

    #[test]
    fn output_address_rejects_wrong_network() {
        let secp = Secp256k1::new();
        let keypair = ZKKeyPair::new(&secp, &mut OsRng);
        let address = Address::p2wpkh(
            &PublicKey::new(keypair.public_key()),
            None,
            &elements::AddressParams::LIQUID,
        );

        assert!(parse_output_address(&address.to_string(), LiquidChain::LiquidRegtest).is_err());
    }

    #[test]
    fn swap_script_debug_redacts_blinding_key() {
        let secp = Secp256k1::new();
        let receiver_keys = ZKKeyPair::new(&secp, &mut OsRng);
        let sender_keys = ZKKeyPair::new(&secp, &mut OsRng);
        let blinding_key = ZKKeyPair::new(&secp, &mut OsRng);
        let script = LiquidSwapScript {
            swap_type: SwapType::ReverseSubmarine,
            side: None,
            funding_addrs: None,
            hashlock: hash160::Hash::hash(&[0; 32]),
            receiver_pubkey: PublicKey::new(receiver_keys.public_key()),
            locktime: LockTime::from_height(200).unwrap(),
            sender_pubkey: PublicKey::new(sender_keys.public_key()),
            blinding_key: Some(blinding_key),
            asset_context: None,
            expected_amount: 0,
        };

        assert!(!format!("{script:?}").contains(&blinding_key.display_secret().to_string()));
    }

    struct StubLiquidClient {
        utxo_error: Option<String>,
        tx: Option<Transaction>,
    }

    #[macros::async_trait]
    impl LiquidClient for StubLiquidClient {
        async fn get_address_utxos(
            &self,
            _address: &elements::Address,
        ) -> Result<Vec<(OutPoint, TxOut)>, Error> {
            match &self.utxo_error {
                Some(message) => Err(Error::Protocol(message.clone())),
                None => Ok(Vec::new()),
            }
        }

        async fn get_tip_height(&self) -> Result<u32, Error> {
            unreachable!()
        }

        async fn get_output_status(
            &self,
            _outpoint: &OutPoint,
            _script_pubkey: &elements::Script,
        ) -> Result<Option<crate::network::OutputStatus>, Error> {
            unreachable!()
        }

        async fn get_genesis_hash(&self) -> Result<BlockHash, Error> {
            Ok(BlockHash::from_byte_array([0; 32]))
        }

        async fn get_tx(&self, _txid: elements::Txid) -> Result<Transaction, Error> {
            self.tx
                .clone()
                .ok_or(Error::Protocol("transaction not found".to_string()))
        }

        async fn broadcast_tx(&self, _signed_tx: &Transaction) -> Result<String, Error> {
            unreachable!()
        }

        fn network(&self) -> LiquidChain {
            LiquidChain::Liquid
        }
    }

    fn unreachable_boltz() -> BoltzApiClientV2 {
        BoltzApiClientV2::new(
            "http://127.0.0.1:9".to_string(),
            Some(std::time::Duration::from_secs(1)),
        )
        .unwrap()
    }

    #[macros::async_test_all]
    async fn claim_without_visible_lockup_does_not_use_boltz_lockup() {
        let (swap_tx, ..) = claim_fixture();
        let client = StubLiquidClient {
            utxo_error: None,
            tx: None,
        };

        let err = swap_tx
            .swap_script
            .fetch_swap_utxo(None, &client, &unreachable_boltz(), "id", SwapTxKind::Claim)
            .await
            .unwrap_err();

        assert_eq!(
            err.message(),
            "Lockup UTXO not yet visible to the chain client"
        );
    }

    #[macros::async_test_all]
    async fn claim_propagates_chain_client_error() {
        let (swap_tx, ..) = claim_fixture();
        let client = StubLiquidClient {
            utxo_error: Some("electrum unavailable".to_string()),
            tx: None,
        };

        let err = swap_tx
            .swap_script
            .fetch_swap_utxo(None, &client, &unreachable_boltz(), "id", SwapTxKind::Claim)
            .await
            .unwrap_err();

        assert_eq!(err.message(), "electrum unavailable");
    }

    #[macros::async_test_all]
    async fn claim_with_utxo_checks_the_provided_utxo() {
        let (swap_tx, ..) = claim_fixture();
        let client = StubLiquidClient {
            utxo_error: None,
            tx: None,
        };
        let output_address = swap_tx.output_address.to_string();
        let utxo = (swap_tx.funding_outpoint, swap_tx.funding_utxo.clone());

        let tx = LiquidSwapTx::new_claim_with_utxo(
            swap_tx.swap_script.clone(),
            output_address.clone(),
            &client,
            utxo.clone(),
        )
        .await
        .unwrap();
        assert_eq!(tx.funding_outpoint, utxo.0);
        assert_eq!(tx.funding_utxo, utxo.1);

        // The same output no longer matches a swap that expects a different amount.
        for delta in [-1i64, 1] {
            let mut script = swap_tx.swap_script.clone();
            script.expected_amount = script.expected_amount.checked_add_signed(delta).unwrap();
            let error = LiquidSwapTx::new_claim_with_utxo(
                script,
                output_address.clone(),
                &client,
                utxo.clone(),
            )
            .await
            .unwrap_err();
            assert!(error.to_string().contains("Liquid swap amount mismatch"));
        }

        let elsewhere = TxOut {
            script_pubkey: Script::new(),
            ..utxo.1.clone()
        };
        let error = LiquidSwapTx::new_claim_with_utxo(
            swap_tx.swap_script.clone(),
            output_address,
            &client,
            (utxo.0, elsewhere),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.message(),
            "Provided UTXO does not pay this swap's script"
        );
    }

    #[macros::async_test_all]
    async fn refund_with_utxo_checks_the_provided_utxo() {
        let (swap_tx, ..) = swap_tx_fixture(SwapType::Submarine, SwapTxKind::Refund);
        let client = StubLiquidClient {
            utxo_error: None,
            tx: None,
        };
        let output_address = swap_tx.output_address.to_string();
        let utxo = (swap_tx.funding_outpoint, swap_tx.funding_utxo.clone());

        // Refunds recover whatever positive amount reached the HTLC.
        let mut script = swap_tx.swap_script.clone();
        script.expected_amount += 1;
        let tx = LiquidSwapTx::new_refund_with_utxo(script, &output_address, &client, utxo.clone())
            .await
            .unwrap();
        assert_eq!(tx.funding_outpoint, utxo.0);
        assert_eq!(tx.funding_utxo, utxo.1);

        let elsewhere = TxOut {
            script_pubkey: Script::new(),
            ..utxo.1.clone()
        };
        let error = LiquidSwapTx::new_refund_with_utxo(
            swap_tx.swap_script.clone(),
            &output_address,
            &client,
            (utxo.0, elsewhere),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.message(),
            "Provided UTXO does not pay this swap's script"
        );
    }

    fn lockup_tx_paying(output: TxOut) -> Transaction {
        Transaction {
            version: 2,
            lock_time: elements::LockTime::ZERO,
            input: vec![],
            output: vec![output],
        }
    }

    #[macros::async_test_all]
    async fn refund_accepts_boltz_lockup_confirmed_by_chain_client() {
        let (swap_tx, ..) = swap_tx_fixture(SwapType::Submarine, SwapTxKind::Refund);
        let boltz_tx = lockup_tx_paying(swap_tx.funding_utxo.clone());
        let client = StubLiquidClient {
            utxo_error: None,
            tx: Some(boltz_tx.clone()),
        };

        let (outpoint, txout) = swap_tx
            .swap_script
            .confirm_lockup_tx(&boltz_tx, &client)
            .await
            .unwrap();

        assert_eq!(outpoint, OutPoint::new(boltz_tx.txid(), 0));
        assert_eq!(txout, swap_tx.funding_utxo);
    }

    #[macros::async_test_all]
    async fn refund_rejects_boltz_lockup_unknown_to_chain_client() {
        let (swap_tx, ..) = swap_tx_fixture(SwapType::Submarine, SwapTxKind::Refund);
        let boltz_tx = lockup_tx_paying(swap_tx.funding_utxo.clone());
        let client = StubLiquidClient {
            utxo_error: None,
            tx: None,
        };

        let err = swap_tx
            .swap_script
            .confirm_lockup_tx(&boltz_tx, &client)
            .await
            .unwrap_err();

        assert_eq!(err.message(), "transaction not found");
    }

    #[macros::async_test_all]
    async fn refund_rejects_boltz_lockup_differing_from_chain_client() {
        let (swap_tx, ..) = swap_tx_fixture(SwapType::Submarine, SwapTxKind::Refund);
        let boltz_tx = lockup_tx_paying(swap_tx.funding_utxo.clone());
        let mut other_tx = boltz_tx.clone();
        other_tx.lock_time = elements::LockTime::from_height(1).unwrap();
        let client = StubLiquidClient {
            utxo_error: None,
            tx: Some(other_tx),
        };

        let err = swap_tx
            .swap_script
            .confirm_lockup_tx(&boltz_tx, &client)
            .await
            .unwrap_err();

        assert!(err
            .message()
            .starts_with("Chain client returned a different transaction for lockup"));
    }

    #[macros::async_test_all]
    async fn refund_rejects_boltz_lockup_not_paying_swap_script() {
        let (swap_tx, ..) = swap_tx_fixture(SwapType::Submarine, SwapTxKind::Refund);
        let mut output = swap_tx.funding_utxo.clone();
        output.script_pubkey = elements::Script::new();
        let boltz_tx = lockup_tx_paying(output);
        let client = StubLiquidClient {
            utxo_error: None,
            tx: Some(boltz_tx.clone()),
        };

        let err = swap_tx
            .swap_script
            .confirm_lockup_tx(&boltz_tx, &client)
            .await
            .unwrap_err();

        assert_eq!(
            err.message(),
            "No Liquid UTXO matched script, asset, amount, and transaction"
        );
    }
}
