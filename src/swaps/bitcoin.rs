use bitcoin::consensus::deserialize;
use bitcoin::hashes::Hash;
use bitcoin::hex::DisplayHex;
use bitcoin::key::rand::rngs::OsRng;
use bitcoin::key::rand::RngCore;
use bitcoin::secp256k1::{Keypair, Message, Secp256k1};
use bitcoin::sighash::Prevouts;
use bitcoin::taproot::{LeafVersion, Signature, TaprootBuilder, TaprootSpendInfo};
use bitcoin::transaction::Version;
use bitcoin::{
    blockdata::script::{Builder, Instruction, ScriptBuf},
    opcodes::{all::*, OP_0},
    Address, OutPoint, PublicKey,
};
use bitcoin::{sighash::SighashCache, Network, Sequence, Transaction, TxIn, TxOut, Witness};
use bitcoin::{Amount, TapLeafHash, TapSighashType, Txid, XOnlyPublicKey};
use elements::pset::serialize::Serialize;
use secp256k1_musig::{
    musig::{self},
    Scalar,
};
use std::str::FromStr;

use crate::util::secrets::rng_32b;
use crate::util::{hex_to_bytes32, script_num_to_u32};
use crate::{error::Error, util::secrets::Preimage};

use bitcoin::{blockdata::locktime::absolute::LockTime, hashes::hash160};

use super::boltz::{
    BoltzApiClientV2, ChainSwapDetails, Cooperative, CreateReverseResponse,
    CreateSubmarineResponse, Side, SwapTree, SwapTxKind, SwapType, ToSign,
};
use super::rgb::RgbHtlcContext;
use super::wrappers::SwapScriptCommon;

use crate::network::{BitcoinChain, BitcoinClient};
use crate::util::fees::{create_tx_with_fee, Fee};

use super::signing::{
    finish_musig, script_path_signature, KeypairSigner, MusigSession, SpendSigner,
};

/// A placeholder BIP340 signature (default sighash type, so 64 bytes), there
/// for the size of a transaction before it is signed.
const STUB_SIGNATURE: [u8; 64] = [0; 64];

fn parse_output_address(address: &str, network: BitcoinChain) -> Result<Address, Error> {
    let address = Address::from_str(address)?;
    if !address.is_valid_for_network(network.into()) {
        return Err(Error::Address("Address validation failed".to_string()));
    }
    Ok(address.assume_checked())
}

/// Bitcoin v2 swap script helper.
// TODO: This should encode the network at global level.
#[derive(Debug, PartialEq, Clone)]
pub struct BtcSwapScript {
    pub swap_type: SwapType,
    // pub swap_id: String,
    pub side: Option<Side>,
    pub funding_addrs: Option<Address>, // we should not store this as a field, since we have a method
    // if we are using it just to recognize regtest, we should consider another strategy
    pub hashlock: hash160::Hash,
    pub receiver_pubkey: PublicKey,
    pub locktime: LockTime,
    pub sender_pubkey: PublicKey,
    /// Exact amount expected at the swap HTLC output, in sats. For an RGB
    /// swap this is the HTLC's `htlcSat`, not the asset amount.
    pub expected_amount: u64,
    /// The RGB allocation the HTLC carries, for a USDT-RGB swap. While it is
    /// set, every uncolored spend path refuses this script: only
    /// [`crate::swaps::rgb::PreparedRgbSpend`] spends it without burning the
    /// asset.
    pub rgb: Option<RgbHtlcContext>,
}

impl BtcSwapScript {
    /// Create the struct for a submarine swap from boltz create swap response.
    pub fn submarine_from_swap_resp(
        create_swap_response: &CreateSubmarineResponse,
        our_pubkey: PublicKey,
    ) -> Result<Self, Error> {
        let claim_script = ScriptBuf::from_hex(&create_swap_response.swap_tree.claim_leaf.output)?;
        let refund_script =
            ScriptBuf::from_hex(&create_swap_response.swap_tree.refund_leaf.output)?;

        let claim_instructions = claim_script.instructions();
        let refund_instructions = refund_script.instructions();

        let mut last_op = OP_0;
        let mut hashlock = None;
        let mut timelock = None;

        for instruction in claim_instructions {
            match instruction {
                Ok(Instruction::PushBytes(bytes)) => {
                    if bytes.len() == 20 {
                        hashlock = Some(hash160::Hash::from_slice(bytes.as_bytes())?);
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
                        timelock =
                            Some(LockTime::from_height(script_num_to_u32(bytes.as_bytes())?)?);
                    } else {
                        continue;
                    }
                }
                _ => continue,
            }
        }

        let hashlock =
            hashlock.ok_or_else(|| Error::Protocol("No hashlock provided".to_string()))?;

        let timelock =
            timelock.ok_or_else(|| Error::Protocol("No timelock provided".to_string()))?;
        if u64::from(timelock.to_consensus_u32()) != create_swap_response.timeout_block_height {
            return Err(Error::Protocol(format!(
                "Timelock mismatch: {},{}",
                timelock.to_consensus_u32(),
                create_swap_response.timeout_block_height
            )));
        }

        let funding_addrs = Address::from_str(&create_swap_response.address)?.assume_checked();
        let rgb = create_swap_response
            .rgb
            .as_ref()
            .map(RgbHtlcContext::from_lock)
            .transpose()?;

        Ok(BtcSwapScript {
            swap_type: SwapType::Submarine,
            // swap_id: create_swap_response.id.clone(),
            side: None,
            funding_addrs: Some(funding_addrs),
            hashlock,
            receiver_pubkey: create_swap_response.claim_public_key,
            locktime: timelock,
            sender_pubkey: our_pubkey,
            expected_amount: rgb
                .as_ref()
                .map_or(create_swap_response.expected_amount, |rgb| rgb.htlc_sat),
            rgb,
        })
    }

    pub fn musig_keyagg_cache(&self) -> musig::KeyAggCache {
        let [a, b] = convert_pubkeys_for_musig(&self.musig_pubkeys());
        musig::KeyAggCache::new(&[&a, &b])
    }

    /// The two keys of the key path, in aggregation order.
    fn musig_pubkeys(&self) -> [bitcoin::secp256k1::PublicKey; 2] {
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

    /// Create the struct for a reverse swap from a boltz create response.
    pub fn reverse_from_swap_resp(
        reverse_response: &CreateReverseResponse,
        our_pubkey: PublicKey,
    ) -> Result<Self, Error> {
        let claim_script = ScriptBuf::from_hex(&reverse_response.swap_tree.claim_leaf.output)?;
        let refund_script = ScriptBuf::from_hex(&reverse_response.swap_tree.refund_leaf.output)?;

        let claim_instructions = claim_script.instructions();
        let refund_instructions = refund_script.instructions();

        let mut last_op = OP_0;
        let mut hashlock = None;
        let mut timelock = None;

        for instruction in claim_instructions {
            match instruction {
                Ok(Instruction::PushBytes(bytes)) => {
                    if bytes.len() == 20 {
                        hashlock = Some(hash160::Hash::from_slice(bytes.as_bytes())?);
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
                        timelock =
                            Some(LockTime::from_height(script_num_to_u32(bytes.as_bytes())?)?);
                    } else {
                        continue;
                    }
                }
                _ => continue,
            }
        }

        let hashlock =
            hashlock.ok_or_else(|| Error::Protocol("No hashlock provided".to_string()))?;

        let timelock =
            timelock.ok_or_else(|| Error::Protocol("No timelock provided".to_string()))?;
        if timelock.to_consensus_u32() != reverse_response.timeout_block_height {
            return Err(Error::Protocol(format!(
                "Timelock mismatch: {},{}",
                timelock.to_consensus_u32(),
                reverse_response.timeout_block_height
            )));
        }

        let funding_addrs = Address::from_str(&reverse_response.lockup_address)?.assume_checked();
        let rgb = reverse_response
            .rgb
            .as_ref()
            .map(RgbHtlcContext::from_lock)
            .transpose()?;

        Ok(BtcSwapScript {
            swap_type: SwapType::ReverseSubmarine,
            // swap_id: reverse_response.id.clone(),
            side: None,
            funding_addrs: Some(funding_addrs),
            hashlock,
            receiver_pubkey: our_pubkey,
            locktime: timelock,
            sender_pubkey: reverse_response.refund_public_key,
            expected_amount: rgb
                .as_ref()
                .map_or(reverse_response.onchain_amount, |rgb| rgb.htlc_sat),
            rgb,
        })
    }

    /// Create the struct for a chain swap from a boltz create response.
    pub fn chain_from_swap_resp(
        side: Side,
        chain_swap_details: ChainSwapDetails,
        our_pubkey: PublicKey,
    ) -> Result<Self, Error> {
        let claim_script = ScriptBuf::from_hex(&chain_swap_details.swap_tree.claim_leaf.output)?;
        let refund_script = ScriptBuf::from_hex(&chain_swap_details.swap_tree.refund_leaf.output)?;

        let claim_instructions = claim_script.instructions();
        let refund_instructions = refund_script.instructions();

        let mut last_op = OP_0;
        let mut hashlock = None;
        let mut timelock = None;

        for instruction in claim_instructions {
            match instruction {
                Ok(Instruction::PushBytes(bytes)) => {
                    if bytes.len() == 20 {
                        hashlock = Some(hash160::Hash::from_slice(bytes.as_bytes())?);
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
                        timelock =
                            Some(LockTime::from_height(script_num_to_u32(bytes.as_bytes())?)?);
                    } else {
                        continue;
                    }
                }
                _ => continue,
            }
        }

        let hashlock =
            hashlock.ok_or_else(|| Error::Protocol("No hashlock provided".to_string()))?;

        let timelock =
            timelock.ok_or_else(|| Error::Protocol("No timelock provided".to_string()))?;
        if timelock.to_consensus_u32() != chain_swap_details.timeout_block_height {
            return Err(Error::Protocol(format!(
                "Timelock mismatch: {},{}",
                timelock.to_consensus_u32(),
                chain_swap_details.timeout_block_height
            )));
        }

        let funding_addrs = Address::from_str(&chain_swap_details.lockup_address)?.assume_checked();

        let (sender_pubkey, receiver_pubkey) = match side {
            Side::Lockup => (our_pubkey, chain_swap_details.server_public_key),
            Side::Claim => (chain_swap_details.server_public_key, our_pubkey),
        };

        Ok(BtcSwapScript {
            swap_type: SwapType::Chain,
            // swap_id: reverse_response.id.clone(),
            side: Some(side),
            funding_addrs: Some(funding_addrs),
            hashlock,
            receiver_pubkey,
            locktime: timelock,
            sender_pubkey,
            expected_amount: chain_swap_details.amount,
            rgb: None,
        })
    }

    /// Wire leaves must match the tree the SDK will spend, including version
    /// and every script byte; parsing only the hash and timeout is insufficient.
    pub(crate) fn validate_response_tree(&self, tree: &SwapTree) -> Result<(), Error> {
        let version = LeafVersion::TapScript.to_consensus();
        if tree.claim_leaf.version != version || tree.refund_leaf.version != version {
            return Err(Error::Protocol(format!(
                "Bitcoin swap tree must use leaf version {version:#04x}"
            )));
        }
        if ScriptBuf::from_hex(&tree.claim_leaf.output)? != self.claim_script()
            || ScriptBuf::from_hex(&tree.refund_leaf.output)? != self.refund_script()
        {
            return Err(Error::Protocol(
                "Bitcoin swap tree contains non-canonical claim or refund script".to_string(),
            ));
        }
        Ok(())
    }

    pub(crate) fn claim_script(&self) -> ScriptBuf {
        match self.swap_type {
            SwapType::Submarine => Builder::new()
                .push_opcode(OP_HASH160)
                .push_slice(self.hashlock.to_byte_array())
                .push_opcode(OP_EQUALVERIFY)
                .push_x_only_key(&self.receiver_pubkey.inner.x_only_public_key().0)
                .push_opcode(OP_CHECKSIG)
                .into_script(),

            SwapType::ReverseSubmarine | SwapType::Chain => Builder::new()
                .push_opcode(OP_SIZE)
                .push_int(32)
                .push_opcode(OP_EQUALVERIFY)
                .push_opcode(OP_HASH160)
                .push_slice(self.hashlock.to_byte_array())
                .push_opcode(OP_EQUALVERIFY)
                .push_x_only_key(&self.receiver_pubkey.inner.x_only_public_key().0)
                .push_opcode(OP_CHECKSIG)
                .into_script(),
        }
    }

    pub(crate) fn refund_script(&self) -> ScriptBuf {
        // Refund scripts are same for all swap types
        Builder::new()
            .push_x_only_key(&self.sender_pubkey.inner.x_only_public_key().0)
            .push_opcode(OP_CHECKSIGVERIFY)
            .push_lock_time(self.locktime)
            .push_opcode(OP_CLTV)
            .into_script()
    }

    /// Internally used to convert struct into a bitcoin::Script type
    pub(crate) fn taproot_spendinfo(&self) -> Result<TaprootSpendInfo, Error> {
        let secp = Secp256k1::new();

        // Setup Key Aggregation cache
        // let pubkeys = [self.receiver_pubkey.inner, self.sender_pubkey.inner];

        let key_agg_cache = self.musig_keyagg_cache();

        // Construct the Taproot
        let internal_key = key_agg_cache.agg_pk();

        let taproot_builder = TaprootBuilder::new();

        let taproot_builder =
            taproot_builder.add_leaf_with_ver(1, self.claim_script(), LeafVersion::TapScript)?;
        let taproot_builder =
            taproot_builder.add_leaf_with_ver(1, self.refund_script(), LeafVersion::TapScript)?;

        let taproot_spend_info =
            match taproot_builder.finalize(&secp, convert_xonly_key(internal_key)) {
                Ok(r) => r,
                Err(e) => {
                    return Err(Error::Taproot(format!(
                        "Could not finalize taproot constructions: {e:?}"
                    )))
                }
            };

        // Verify taproot construction, only if we have funding address previously known.
        // Which will be None only for regtest integration tests, so verification will be skipped for them.
        if let Some(funding_address) = &self.funding_addrs {
            let claim_key = taproot_spend_info.output_key();

            let lockup_spk = funding_address.script_pubkey();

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

            let lockup_xonly_pubkey =
                XOnlyPublicKey::from_slice(lockup_xonly_pubkey_bytes.as_bytes())?;

            if lockup_xonly_pubkey != claim_key.to_x_only_public_key() {
                return Err(Error::Protocol(format!(
                    "Taproot construction Failed. Lockup Pubkey: {lockup_xonly_pubkey}, Claim Pubkey {claim_key}"
                )));
            }

            log::info!("Taproot creation and verification success!");
        }

        Ok(taproot_spend_info)
    }

    /// Get taproot address for the swap script.
    pub fn to_address(&self, network: BitcoinChain) -> Result<Address, Error> {
        let spend_info = self.taproot_spendinfo()?;
        let output_key = spend_info.output_key();

        let network: Network = network.into();

        Ok(Address::p2tr_tweaked(output_key, network))
    }

    pub fn validate_address(&self, chain: BitcoinChain, address: String) -> Result<(), Error> {
        let to_address = self.to_address(chain)?;
        if to_address.to_string() == address {
            Ok(())
        } else {
            Err(Error::Protocol("Script/LockupAddress Mismatch".to_string()))
        }
    }

    /// Whether the HTLC carries an RGB allocation.
    pub fn is_rgb(&self) -> bool {
        self.rgb.is_some()
    }

    /// Refuse an uncolored spend of an RGB HTLC: it would burn the asset.
    pub(crate) fn ensure_not_rgb(&self) -> Result<(), Error> {
        if self.is_rgb() {
            return Err(Error::Protocol(
                "RGB HTLCs are spent only through the colored PSBT flow \
                 (prepare_rgb_claim / prepare_rgb_refund): an uncolored spend burns the asset"
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// The script-path witness for input `input_index` of `tx`, a colored RGB
    /// spend of this HTLC, signed over every input's previous output.
    ///
    /// A claim takes the preimage and the receiver's key, a refund the
    /// sender's key; anything else is refused before signing.
    pub(crate) fn rgb_leaf_witness(
        &self,
        kind: SwapTxKind,
        tx: &Transaction,
        input_index: usize,
        prevouts: &[TxOut],
        keys: &Keypair,
        preimage: Option<&Preimage>,
    ) -> Result<Witness, Error> {
        if prevouts.len() != tx.input.len() {
            return Err(Error::Protocol(
                "Every input's previous output is needed to sign".to_string(),
            ));
        }
        let (leaf, signer, preimage_bytes) = match kind {
            SwapTxKind::Claim => {
                let preimage = preimage.ok_or_else(|| {
                    Error::Protocol("No preimage provided while signing.".to_string())
                })?;
                if preimage.hash160 != self.hashlock {
                    return Err(Error::Protocol(
                        "Preimage does not match the swap's hashlock".to_string(),
                    ));
                }
                let bytes = preimage.bytes.ok_or_else(|| {
                    Error::Protocol("No preimage provided while signing.".to_string())
                })?;
                (self.claim_script(), self.receiver_pubkey, Some(bytes))
            }
            SwapTxKind::Refund => (self.refund_script(), self.sender_pubkey, None),
        };
        if keys.public_key() != signer.inner {
            return Err(Error::Protocol(format!(
                "The key does not sign this swap's {kind:?} leaf"
            )));
        }
        if kind == SwapTxKind::Refund
            && (tx.lock_time != self.locktime || tx.input[input_index].sequence == Sequence::MAX)
        {
            return Err(Error::Protocol(
                "A refund must lock to the swap timeout with a non-final sequence".to_string(),
            ));
        }

        let leaf_hash = TapLeafHash::from_script(&leaf, LeafVersion::TapScript);
        let sighash = SighashCache::new(tx).taproot_script_spend_signature_hash(
            input_index,
            &Prevouts::All(prevouts),
            leaf_hash,
            TapSighashType::Default,
        )?;
        let msg = Message::from_digest_slice(sighash.as_byte_array())?;
        let signature = Signature {
            signature: Secp256k1::new().sign_schnorr(&msg, keys),
            sighash_type: TapSighashType::Default,
        };
        let control_block = self
            .taproot_spendinfo()?
            .control_block(&(leaf.clone(), LeafVersion::TapScript))
            .ok_or(Error::Taproot(
                "Control block calculation failed".to_string(),
            ))?;

        let mut witness = Witness::new();
        witness.push(signature.to_vec());
        if let Some(bytes) = preimage_bytes {
            witness.push(bytes);
        }
        witness.push(leaf.as_bytes());
        witness.push(control_block.serialize());
        Ok(witness)
    }

    /// Get the balance of the script
    pub async fn get_balance<BC: BitcoinClient + ?Sized>(
        &self,
        bitcoin_client: &BC,
    ) -> Result<(u64, i64), Error> {
        bitcoin_client
            .get_address_balance(&self.to_address(bitcoin_client.network())?)
            .await
    }

    /// Fetch (utxo,amount) pairs for all utxos of the script_pubkey of this swap.
    pub async fn fetch_utxos<BC: BitcoinClient + ?Sized>(
        &self,
        bitcoin_client: &BC,
    ) -> Result<Vec<(OutPoint, TxOut)>, Error> {
        bitcoin_client
            .get_address_utxos(&self.to_address(bitcoin_client.network())?)
            .await
    }

    /// Fetch (utxo,amount) pairs for the utxos of confirmed transactions of
    /// the script_pubkey of this swap.
    pub async fn fetch_confirmed_utxos<BC: BitcoinClient + ?Sized>(
        &self,
        bitcoin_client: &BC,
    ) -> Result<Vec<(OutPoint, TxOut)>, Error> {
        bitcoin_client
            .get_confirmed_address_utxos(&self.to_address(bitcoin_client.network())?)
            .await
    }

    pub(crate) async fn fetch_swap_utxo<BC: BitcoinClient + ?Sized>(
        &self,
        lockup_tx: Option<&Transaction>,
        bitcoin_client: &BC,
        kaleidoswap: &BoltzApiClientV2,
        swap_id: &str,
        tx_kind: SwapTxKind,
    ) -> Result<(OutPoint, TxOut), Error> {
        let outpoint = match lockup_tx {
            Some(tx) => self.find_utxo(tx, bitcoin_client.network(), tx_kind),
            None => match (self.fetch_utxos(bitcoin_client).await, tx_kind.clone()) {
                (Ok(v), _) => self.select_utxo(v, bitcoin_client.network(), None, tx_kind),
                (Err(e), SwapTxKind::Claim) => Err(e),
                (Err(_), SwapTxKind::Refund) => self
                    .fetch_confirmed_lockup_utxo_boltz(bitcoin_client, kaleidoswap, swap_id)
                    .await
                    .map(Some),
            },
        }?;

        outpoint.ok_or(Error::Protocol(
            "No Bitcoin UTXO detected for this script".to_string(),
        ))
    }

    /// Pick the swap HTLC output from `candidates`.
    ///
    /// Exact amounts are part of the security contract for claims: a claim
    /// publishes the preimage, which is the only thing keeping the counterparty
    /// from taking our side of the swap, so we must never spend that secret
    /// against a lockup that is short of what the swap was created for. Refunds
    /// keep the historical behavior and recover whatever positive amount actually
    /// reached the correctly identified HTLC, including underpayments — there is
    /// no secret at stake and refusing would strand the funds.
    ///
    /// Mirrors `LiquidSwapScript::select_utxo`, which enforces the same contract
    /// on the Liquid side.
    pub(crate) fn select_utxo(
        &self,
        candidates: impl IntoIterator<Item = (OutPoint, TxOut)>,
        network: BitcoinChain,
        expected_txid: Option<Txid>,
        tx_kind: SwapTxKind,
    ) -> Result<Option<(OutPoint, TxOut)>, Error> {
        let address = self.to_address(network)?;
        let script_pubkey = address.script_pubkey();
        let require_exact_amount = tx_kind == SwapTxKind::Claim;
        let mut first_validation_error = None;

        for (outpoint, output) in candidates {
            if output.script_pubkey != script_pubkey
                || expected_txid.is_some_and(|txid| outpoint.txid != txid)
            {
                continue;
            }

            let value = output.value.to_sat();
            if value == self.expected_amount || (!require_exact_amount && value > 0) {
                return Ok(Some((outpoint, output)));
            }

            first_validation_error.get_or_insert_with(|| {
                Error::Protocol(format!(
                    "Bitcoin swap amount mismatch: expected {}, got {}",
                    self.expected_amount, value
                ))
            });
        }

        match first_validation_error {
            Some(error) => Err(error),
            None => Ok(None),
        }
    }

    pub(crate) fn find_utxo(
        &self,
        tx: &Transaction,
        network: BitcoinChain,
        tx_kind: SwapTxKind,
    ) -> Result<Option<(OutPoint, TxOut)>, Error> {
        let txid = tx.compute_txid();
        let candidates = tx
            .output
            .iter()
            .cloned()
            .enumerate()
            .map(|(vout, output)| (OutPoint::new(txid, vout as u32), output));
        self.select_utxo(candidates, network, Some(txid), tx_kind)
    }

    /// Fetch utxo for script from BoltzApi
    pub async fn fetch_lockup_utxo_boltz(
        &self,
        network: BitcoinChain,
        kaleidoswap: &BoltzApiClientV2,
        swap_id: &str,
        tx_kind: SwapTxKind,
    ) -> Result<Option<(OutPoint, TxOut)>, Error> {
        let tx = self
            .fetch_lockup_tx_boltz(kaleidoswap, swap_id, tx_kind.clone())
            .await?;
        self.find_utxo(&tx, network, tx_kind)
    }

    /// Refund fallback: take the lockup txid from the maker, then read the
    /// lockup output from the chain client's copy of that transaction.
    ///
    /// "Confirmed" means the chain client returns the transaction by its txid,
    /// so a mempool transaction passes; it does not wait for a block.
    pub(crate) async fn fetch_confirmed_lockup_utxo_boltz<BC: BitcoinClient + ?Sized>(
        &self,
        bitcoin_client: &BC,
        kaleidoswap: &BoltzApiClientV2,
        swap_id: &str,
    ) -> Result<(OutPoint, TxOut), Error> {
        let boltz_tx = self
            .fetch_lockup_tx_boltz(kaleidoswap, swap_id, SwapTxKind::Refund)
            .await?;
        self.confirm_lockup_tx(&boltz_tx, bitcoin_client).await
    }

    pub(crate) async fn confirm_lockup_tx<BC: BitcoinClient + ?Sized>(
        &self,
        boltz_tx: &Transaction,
        bitcoin_client: &BC,
    ) -> Result<(OutPoint, TxOut), Error> {
        let txid = boltz_tx.compute_txid();
        let tx = bitcoin_client.get_tx(txid).await?;
        if tx.compute_txid() != txid {
            return Err(Error::Protocol(format!(
                "Chain client returned a different transaction for lockup {txid}"
            )));
        }
        self.find_utxo(&tx, bitcoin_client.network(), SwapTxKind::Refund)?
            .ok_or(Error::Protocol(
                "No Bitcoin UTXO detected for this script".to_string(),
            ))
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
                    let chain_txs = kaleidoswap.get_chain_txs(swap_id).await?;
                    let transaction = chain_txs
                        .server_lock
                        .ok_or(Error::Protocol(
                            "No server_lock transaction for Chain Swap available".to_string(),
                        ))?
                        .transaction;
                    (transaction.id, transaction.hex)
                }
                SwapTxKind::Refund => {
                    let chain_txs = kaleidoswap.get_chain_txs(swap_id).await?;
                    let transaction = chain_txs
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
        let expected_txid = Txid::from_str(&expected_txid)
            .map_err(|e| Error::Protocol(format!("Invalid lockup transaction ID: {e}")))?;
        let tx: Transaction = deserialize(&hex::decode(hex)?)?;
        let actual_txid = tx.compute_txid();
        if actual_txid != expected_txid {
            return Err(Error::Protocol(format!(
                "Lockup transaction ID mismatch: {actual_txid},{expected_txid}"
            )));
        }
        Ok(tx)
    }
}

/// A structure representing either a Claim or a Refund Tx.
/// This Tx spends from the HTLC.
#[derive(Debug, Clone)]
pub struct BtcSwapTx {
    pub kind: SwapTxKind, // These fields needs to be public to do manual creation in IT.
    pub swap_script: BtcSwapScript,
    pub output_address: Address,
    /// Extra fixed-amount outputs paid in addition to `output_address`.
    /// `output_address` receives the remainder (input - fee - sum of these)
    /// and always stays at output index 0.
    pub additional_outputs: Vec<(Address, u64)>,
    /// All utxos for the script_pubkey of this swap, at this point in time:
    /// - the initial lockup utxo, if not yet spent (claimed or refunded)
    /// - any further utxos, if not yet spent
    pub utxos: Vec<(OutPoint, TxOut)>,
}

/// Leaves out the outputs another transaction already spends, in the mempool
/// too: with one of them in it, a refund of the others would be refused.
/// Unconfirmed ones wait while any is confirmed: a refund that spends one is
/// dropped with it.
async fn unspent_outputs<BC: BitcoinClient + ?Sized>(
    bitcoin_client: &BC,
    utxos: Vec<(OutPoint, TxOut)>,
) -> Result<Vec<(OutPoint, TxOut)>, Error> {
    let mut unspent = Vec::new();
    for (outpoint, output) in utxos {
        let status = bitcoin_client
            .get_output_status(&outpoint, &output.script_pubkey)
            .await?;
        if status.is_none_or(|s| s.spend == crate::network::OutputSpend::Unspent) {
            let confirmed = status.is_some_and(|s| s.block_height.is_some());
            unspent.push((confirmed, (outpoint, output)));
        }
    }
    let any_confirmed = unspent.iter().any(|(confirmed, _)| *confirmed);
    Ok(unspent
        .into_iter()
        .filter(|(confirmed, _)| *confirmed || !any_confirmed)
        .map(|(_, utxo)| utxo)
        .collect())
}

impl BtcSwapTx {
    pub fn validate_lockup_amount(&self, expected_amount: u64) -> Result<(), Error> {
        let actual_amount = self
            .utxos
            .first()
            .ok_or(Error::Protocol(
                "No Bitcoin UTXO available for amount validation".to_string(),
            ))?
            .1
            .value;
        let expected_amount = Amount::from_sat(expected_amount);
        if actual_amount != expected_amount {
            return Err(Error::Protocol(format!(
                "Lockup amount mismatch: {actual_amount} != {expected_amount}"
            )));
        }
        Ok(())
    }

    /// Craft a new ClaimTx. Only works for Reverse and Chain Swaps.
    /// Returns None, if the HTLC utxo doesn't exist for the swap.
    pub async fn new_claim<BC: BitcoinClient + ?Sized>(
        swap_script: BtcSwapScript,
        claim_address: String,
        bitcoin_client: &BC,
        kaleidoswap: &BoltzApiClientV2,
        swap_id: String,
    ) -> Result<BtcSwapTx, Error> {
        swap_script.ensure_not_rgb()?;
        let utxo = swap_script
            .fetch_swap_utxo(
                None,
                bitcoin_client,
                kaleidoswap,
                &swap_id,
                SwapTxKind::Claim,
            )
            .await?;
        Self::new_claim_with_utxo(swap_script, claim_address, bitcoin_client, utxo)
    }

    /// Craft a new ClaimTx from a confirmed lockup only, so Boltz cannot
    /// double-spend the lockup after a claim reveals the preimage. Fails, for
    /// the caller to retry, until the chain client sees the lockup confirmed.
    /// Only works for Reverse and Chain Swaps.
    pub async fn new_claim_confirmed<BC: BitcoinClient + ?Sized>(
        swap_script: BtcSwapScript,
        claim_address: String,
        bitcoin_client: &BC,
    ) -> Result<BtcSwapTx, Error> {
        let confirmed = swap_script.fetch_confirmed_utxos(bitcoin_client).await?;
        let utxo = swap_script
            .select_utxo(confirmed, bitcoin_client.network(), None, SwapTxKind::Claim)?
            .ok_or(Error::Protocol(
                "Bitcoin lockup not yet confirmed for this script".to_string(),
            ))?;
        Self::new_claim_with_utxo(swap_script, claim_address, bitcoin_client, utxo)
    }

    /// Craft a new ClaimTx from a caller-provided lockup UTXO, without any Boltz
    /// API access. Only works for Reverse and Chain Swaps.
    ///
    /// The UTXO goes through the same checks as [`Self::new_claim`]: it must
    /// pay this swap's script and carry exactly the swap's expected amount,
    /// or construction fails. [`BtcSwapScript::fetch_utxos`] returns every
    /// UTXO at the swap address unfiltered, so pass the candidate you intend
    /// to claim and expect an error for any other.
    pub fn new_claim_with_utxo<BC: BitcoinClient + ?Sized>(
        swap_script: BtcSwapScript,
        claim_address: String,
        bitcoin_client: &BC,
        utxo: (OutPoint, TxOut),
    ) -> Result<BtcSwapTx, Error> {
        swap_script.ensure_not_rgb()?;
        if swap_script.swap_type == SwapType::Submarine {
            return Err(Error::Protocol(
                "Claim transactions cannot be constructed for Submarine swaps.".to_string(),
            ));
        }

        let network = bitcoin_client.network();
        let address = parse_output_address(&claim_address, network)?;
        let utxo = swap_script
            .select_utxo([utxo], network, None, SwapTxKind::Claim)?
            .ok_or(Error::Protocol(
                "Provided UTXO does not pay this swap's script".to_string(),
            ))?;

        Ok(BtcSwapTx {
            kind: SwapTxKind::Claim,
            swap_script,
            output_address: address,
            additional_outputs: Vec::new(),
            utxos: vec![utxo], // When claiming, we only consider the first utxo
        })
    }

    /// Add fixed-amount outputs (in satoshis) paid in addition to the primary
    /// output address. The primary output receives the remainder
    /// (input - fee - sum of additional outputs) and stays at output index 0,
    /// with the additional outputs following in the given order.
    ///
    /// Calling this again replaces the previously set list. Construction
    /// enforces balance (no overflow, no overspend) and rejects any output —
    /// including the computed primary remainder — below the dust threshold
    /// for its script type: a transaction that cannot be relayed cannot
    /// confirm before the swap timeout. Cooperative signing commits to every
    /// output, including the additional ones.
    pub fn with_additional_outputs(mut self, additional_outputs: Vec<(Address, u64)>) -> Self {
        self.additional_outputs = additional_outputs;
        self
    }

    /// Construct a RefundTX corresponding to the swap_script. Only works for Submarine and Chain Swaps.
    /// Returns None, if the HTLC UTXO for the swap doesn't exist in blockhcian.
    pub async fn new_refund<BC: BitcoinClient + ?Sized>(
        swap_script: BtcSwapScript,
        refund_address: &str,
        bitcoin_client: &BC,
        kaleidoswap: &BoltzApiClientV2,
        swap_id: String,
    ) -> Result<BtcSwapTx, Error> {
        swap_script.ensure_not_rgb()?;
        if swap_script.swap_type == SwapType::ReverseSubmarine {
            return Err(Error::Protocol(
                "Refund Txs cannot be constructed for Reverse Submarine Swaps.".to_string(),
            ));
        }

        let address = parse_output_address(refund_address, bitcoin_client.network())?;

        let utxos = match swap_script.fetch_utxos(bitcoin_client).await {
            Ok(r) if r.len() > 1 => unspent_outputs(bitcoin_client, r).await?,
            Ok(r) => r,
            Err(_) => vec![
                swap_script
                    .fetch_confirmed_lockup_utxo_boltz(bitcoin_client, kaleidoswap, &swap_id)
                    .await?,
            ],
        };

        match utxos.is_empty() {
            true => Err(Error::Protocol(
                "No Bitcoin UTXO detected for this script".to_string(),
            )),
            false => Ok(BtcSwapTx {
                kind: SwapTxKind::Refund,
                swap_script,
                output_address: address,
                additional_outputs: Vec::new(),
                utxos,
            }),
        }
    }

    /// Construct a RefundTx from caller-provided lockup UTXOs, without any Boltz
    /// API access. Only works for Submarine and Chain Swaps.
    ///
    /// Every UTXO goes through the same checks as [`Self::new_refund`]: it must
    /// pay this swap's script with a positive amount, or construction fails.
    /// The UTXOs can come from [`BtcSwapScript::fetch_utxos`].
    pub fn new_refund_with_utxo<BC: BitcoinClient + ?Sized>(
        swap_script: BtcSwapScript,
        refund_address: &str,
        bitcoin_client: &BC,
        utxos: Vec<(OutPoint, TxOut)>,
    ) -> Result<BtcSwapTx, Error> {
        swap_script.ensure_not_rgb()?;
        if swap_script.swap_type == SwapType::ReverseSubmarine {
            return Err(Error::Protocol(
                "Refund Txs cannot be constructed for Reverse Submarine Swaps.".to_string(),
            ));
        }

        if utxos.is_empty() {
            return Err(Error::Protocol(
                "No Bitcoin UTXO detected for this script".to_string(),
            ));
        }

        let network = bitcoin_client.network();
        let address = parse_output_address(refund_address, network)?;
        let utxos = utxos
            .into_iter()
            .map(|utxo| {
                swap_script
                    .select_utxo([utxo], network, None, SwapTxKind::Refund)?
                    .ok_or(Error::Protocol(
                        "Provided UTXO does not pay this swap's script".to_string(),
                    ))
            })
            .collect::<Result<Vec<_>, Error>>()?;

        Ok(BtcSwapTx {
            kind: SwapTxKind::Refund,
            swap_script,
            output_address: address,
            additional_outputs: Vec::new(),
            utxos,
        })
    }

    /// Compute the Musig partial signature.
    /// This is used to cooperatively settle a Submarine or Chain Swap.
    pub fn partial_sign(
        &self,
        keys: &Keypair,
        pub_nonce: &str,
        transaction_hash: &str,
    ) -> Result<(musig::PartialSignature, musig::PublicNonce), Error> {
        self.swap_script
            .partial_sign(keys, pub_nonce, transaction_hash)
    }

    /// Sign a claim transaction.
    /// Errors if called on a Submarine Swap or Refund Tx.
    /// If the claim is cooperative, provide the other party's partial sigs.
    /// If this is None, transaction will be claimed via taproot script path.
    pub async fn sign_claim(
        &self,
        keys: &Keypair,
        preimage: &Preimage,
        fee: Fee,
        is_cooperative: Option<Cooperative<'_>>,
    ) -> Result<Transaction, Error> {
        self.sign_claim_with(&KeypairSigner::new(*keys), preimage, fee, is_cooperative)
            .await
    }

    /// [`Self::sign_claim`] with the swap key behind a [`SpendSigner`].
    pub async fn sign_claim_with(
        &self,
        signer: &dyn SpendSigner,
        preimage: &Preimage,
        fee: Fee,
        is_cooperative: Option<Cooperative<'_>>,
    ) -> Result<Transaction, Error> {
        self.swap_script.ensure_not_rgb()?;
        if self.swap_script.swap_type == SwapType::Submarine {
            return Err(Error::Protocol(
                "Claim Tx signing is not applicable for Submarine Swaps".to_string(),
            ));
        }

        if self.kind == SwapTxKind::Refund {
            return Err(Error::Protocol(
                "Cannot sign claim with refund-type BtcSwapTx".to_string(),
            ));
        }

        if self.utxos.is_empty() {
            return Err(Error::Protocol(
                "No Bitcoin UTXO available for claim transaction".to_string(),
            ));
        }

        let preimage_bytes = preimage.bytes.ok_or(Error::Protocol(
            "No preimage provided while signing.".to_string(),
        ))?;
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
            |tx| tx.vsize(),
        )?;
        let prevout = &self.utxos.first().unwrap().1;

        let Some(Cooperative {
            boltz_api,
            swap_id,
            signature,
            ..
        }) = is_cooperative
        else {
            // Script path: the witness was stubbed with a placeholder
            // signature of the same size.
            let leaf_hash =
                TapLeafHash::from_script(&self.swap_script.claim_script(), LeafVersion::TapScript);
            let sighash = SighashCache::new(claim_tx.clone()).taproot_script_spend_signature_hash(
                0,
                &Prevouts::All(&[prevout]),
                leaf_hash,
                TapSighashType::Default,
            )?;
            let signature = script_path_signature(signer, *sighash.as_byte_array()).await?;
            claim_tx.input[0].witness = Self::with_signature(&claim_tx.input[0].witness, signature);
            return Ok(claim_tx);
        };

        let claim_tx_taproot_hash = SighashCache::new(claim_tx.clone())
            .taproot_key_spend_signature_hash(
                0,
                &Prevouts::All(&[prevout]),
                bitcoin::TapSighashType::Default,
            )?;
        let msg = *claim_tx_taproot_hash.as_byte_array();
        let session = self.swap_script.musig_session(msg)?;
        let claim_pub_nonce = signer.musig_nonce(&session).await?;

        let claim_tx_hex = claim_tx.serialize().to_lower_hex_string();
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
                    .get_reverse_partial_sig(&swap_id, preimage, &claim_pub_nonce, &claim_tx_hex)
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

        claim_tx.input[0].witness = self.key_path_witness(schnorr_sig, msg)?;
        Ok(claim_tx)
    }

    /// The key-path witness for an aggregated signature, checked against the
    /// output key first.
    fn key_path_witness(
        &self,
        schnorr_sig: secp256k1_musig::schnorr::Signature,
        msg: [u8; 32],
    ) -> Result<Witness, Error> {
        let final_schnorr_sig = Signature {
            signature: convert_schnorr_signature(schnorr_sig),
            sighash_type: TapSighashType::Default,
        };
        let output_key = self.swap_script.taproot_spendinfo()?.output_key();
        Secp256k1::verification_only().verify_schnorr(
            &final_schnorr_sig.signature,
            &bitcoin::secp256k1::Message::from_digest(msg),
            &output_key.to_x_only_public_key(),
        )?;
        let mut witness = Witness::new();
        witness.push(final_schnorr_sig.to_vec());
        Ok(witness)
    }

    /// `witness` with its first element, a placeholder signature, replaced.
    fn with_signature(
        witness: &Witness,
        signature: bitcoin::secp256k1::schnorr::Signature,
    ) -> Witness {
        let final_sig = Signature {
            signature,
            sighash_type: TapSighashType::Default,
        };
        let mut signed = Witness::new();
        signed.push(final_sig.to_vec());
        for element in witness.iter().skip(1) {
            signed.push(element);
        }
        signed
    }

    /// Build the payment outputs: the primary output (which receives the
    /// remainder) at index 0, followed by any additional fixed-amount outputs.
    ///
    /// Construction rejects any output, including the computed primary
    /// remainder, below the dust threshold for its script type.
    fn create_payment_outputs(
        &self,
        input_value: Amount,
        absolute_fees: u64,
    ) -> Result<Vec<TxOut>, Error> {
        let total_additional =
            self.additional_outputs
                .iter()
                .try_fold(0u64, |sum, (_, amount)| {
                    sum.checked_add(*amount).ok_or(Error::Protocol(
                        "Additional output amounts overflow.".to_string(),
                    ))
                })?;

        let primary_value = input_value
            .checked_sub(Amount::from_sat(absolute_fees))
            .and_then(|value| value.checked_sub(Amount::from_sat(total_additional)))
            .ok_or(Error::Protocol(format!(
                "Output value {} is less than fees {absolute_fees} plus additional outputs {total_additional}",
                input_value.to_sat()
            )))?;

        let mut outputs = Vec::with_capacity(1 + self.additional_outputs.len());
        let primary_spk = self.output_address.script_pubkey();
        let primary_dust = primary_spk.minimal_non_dust();
        if primary_value < primary_dust {
            return Err(Error::Protocol(format!(
                "Primary output of {} sat is below the {} sat dust threshold; a dust output cannot be relayed and a swap transaction that cannot confirm risks the timeout",
                primary_value.to_sat(),
                primary_dust.to_sat()
            )));
        }
        outputs.push(TxOut {
            script_pubkey: primary_spk,
            value: primary_value,
        });
        for (address, amount) in &self.additional_outputs {
            let script_pubkey = address.script_pubkey();
            let dust = script_pubkey.minimal_non_dust();
            let value = Amount::from_sat(*amount);
            if value < dust {
                return Err(Error::Protocol(format!(
                    "Additional output of {amount} sat to {address} is below the {} sat dust threshold",
                    dust.to_sat()
                )));
            }
            outputs.push(TxOut {
                script_pubkey,
                value,
            });
        }

        Ok(outputs)
    }

    fn create_claim(
        &self,
        preimage: &Preimage,
        absolute_fees: u64,
        is_cooperative: bool,
    ) -> Result<Transaction, Error> {
        let preimage_bytes = preimage.bytes.ok_or(Error::Protocol(
            "No preimage provided while signing.".to_string(),
        ))?;

        // For claim, we only consider 1 utxo
        let utxo = self.utxos.first().ok_or(Error::Protocol(
            "No Bitcoin UTXO detected for this script".to_string(),
        ))?;

        let txin = TxIn {
            previous_output: utxo.0,
            sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
            script_sig: ScriptBuf::new(),
            witness: Witness::new(),
        };

        let output = self.create_payment_outputs(utxo.1.value, absolute_fees)?;

        let mut claim_tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![txin],
            output,
        };

        if is_cooperative {
            claim_tx.input[0].witness = Self::stubbed_cooperative_witness();
        } else {
            // Script path. The signature is a placeholder of the same size,
            // replaced once the transaction is final.
            claim_tx.input[0].sequence = Sequence::ZERO;

            let control_block = self
                .swap_script
                .taproot_spendinfo()?
                .control_block(&(self.swap_script.claim_script(), LeafVersion::TapScript))
                .ok_or(Error::Taproot(
                    "Control block calculation failed".to_string(),
                ))?;

            let mut witness = Witness::new();

            witness.push(STUB_SIGNATURE);
            witness.push(preimage_bytes);
            witness.push(self.swap_script.claim_script().as_bytes());
            witness.push(control_block.serialize());

            claim_tx.input[0].witness = witness;
        }

        Ok(claim_tx)
    }

    /// Sign a refund transaction.
    /// Errors if called for a Reverse Swap.
    pub async fn sign_refund(
        &self,
        keys: &Keypair,
        fee: Fee,
        is_cooperative: Option<Cooperative<'_>>,
    ) -> Result<Transaction, Error> {
        self.sign_refund_with(&KeypairSigner::new(*keys), fee, is_cooperative)
            .await
    }

    /// [`Self::sign_refund`] with the swap key behind a [`SpendSigner`].
    pub async fn sign_refund_with(
        &self,
        signer: &dyn SpendSigner,
        fee: Fee,
        is_cooperative: Option<Cooperative<'_>>,
    ) -> Result<Transaction, Error> {
        self.swap_script.ensure_not_rgb()?;
        if self.swap_script.swap_type == SwapType::ReverseSubmarine {
            return Err(Error::Protocol(
                "Refund Tx signing is not applicable for Reverse Submarine Swaps".to_string(),
            ));
        }

        if self.kind == SwapTxKind::Claim {
            return Err(Error::Protocol(
                "Cannot sign refund with a claim-type BtcSwapTx".to_string(),
            ));
        }

        let mut refund_tx = create_tx_with_fee(
            fee,
            |fee| self.create_refund(fee, is_cooperative.is_some()),
            |tx| tx.vsize(),
        )?;
        let tx_outs: Vec<&TxOut> = self.utxos.iter().map(|(_, out)| out).collect();

        let Some(Cooperative {
            boltz_api,
            swap_id,
            swap_auth,
            ..
        }) = is_cooperative
        else {
            // Script path: every input was stubbed with a placeholder
            // signature of the same size.
            let leaf_hash =
                TapLeafHash::from_script(&self.swap_script.refund_script(), LeafVersion::TapScript);
            for input_index in 0..refund_tx.input.len() {
                let sighash = SighashCache::new(refund_tx.clone())
                    .taproot_script_spend_signature_hash(
                        input_index,
                        &Prevouts::All(&tx_outs),
                        leaf_hash,
                        TapSighashType::Default,
                    )?;
                let signature = script_path_signature(signer, *sighash.as_byte_array()).await?;
                refund_tx.input[input_index].witness =
                    Self::with_signature(&refund_tx.input[input_index].witness, signature);
            }
            return Ok(refund_tx);
        };

        refund_tx.lock_time = LockTime::ZERO; // No locktime for cooperative spend

        for input_index in 0..refund_tx.input.len() {
            let refund_tx_taproot_hash = SighashCache::new(refund_tx.clone())
                .taproot_key_spend_signature_hash(
                    input_index,
                    &Prevouts::All(&tx_outs),
                    bitcoin::TapSighashType::Default,
                )?;
            let msg = *refund_tx_taproot_hash.as_byte_array();
            let session = self.swap_script.musig_session(msg)?;
            let pub_nonce = signer.musig_nonce(&session).await?;

            let refund_tx_hex = refund_tx.serialize().to_lower_hex_string();
            let partial_sig_resp = match self.swap_script.swap_type {
                SwapType::Chain => {
                    boltz_api
                        .get_chain_partial_sig_with_swap_auth(
                            &swap_id,
                            input_index,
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
                            input_index,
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
            refund_tx.input[input_index].witness = self.key_path_witness(schnorr_sig, msg)?;
        }

        Ok(refund_tx)
    }

    fn create_refund(
        &self,
        absolute_fees: u64,
        is_cooperative: bool,
    ) -> Result<Transaction, Error> {
        let utxos_amount = self
            .utxos
            .iter()
            .fold(Amount::ZERO, |acc, (_, txo)| acc + txo.value);
        let output = self.create_payment_outputs(utxos_amount, absolute_fees)?;

        let unsigned_inputs = self
            .utxos
            .iter()
            .map(|(outpoint, _txo)| TxIn {
                previous_output: *outpoint,
                script_sig: ScriptBuf::new(),
                sequence: Sequence::MAX,
                witness: Witness::new(),
            })
            .collect();

        let mut refund_tx = Transaction {
            version: Version::TWO,
            lock_time: self.swap_script.locktime,
            input: unsigned_inputs,
            output,
        };

        if is_cooperative {
            for index in 0..refund_tx.input.len() {
                refund_tx.input[index].witness = Self::stubbed_cooperative_witness();
            }
        } else {
            let control_block = self
                .swap_script
                .taproot_spendinfo()?
                .control_block(&(
                    self.swap_script.refund_script().clone(),
                    LeafVersion::TapScript,
                ))
                .ok_or(Error::Protocol(
                    "Control block calculation failed".to_string(),
                ))?;

            // The signatures are placeholders of the same size, replaced
            // once the transaction is final.
            for input_index in 0..refund_tx.input.len() {
                refund_tx.input[input_index].sequence = Sequence::ZERO;
                let mut witness = Witness::new();
                witness.push(STUB_SIGNATURE);
                witness.push(self.swap_script.refund_script().as_bytes());
                witness.push(control_block.serialize());
                refund_tx.input[input_index].witness = witness;
            }
        }

        Ok(refund_tx)
    }

    fn stubbed_cooperative_witness() -> Witness {
        let mut witness = Witness::new();
        // Stub because we don't want to create cooperative signatures here
        // but still be able to have an accurate size estimation
        witness.push(STUB_SIGNATURE);
        witness
    }

    /// Calculate the size of a transaction.
    /// Use this before calling drain to help calculate the absolute fees.
    /// Multiply the size by the fee_rate to get the absolute fees.
    pub fn size(&self, _keys: &Keypair, is_cooperative: bool) -> Result<usize, Error> {
        let dummy_abs_fee = 1;
        let tx = match self.kind {
            SwapTxKind::Claim => {
                let preimage = Preimage::from_vec([0; 32].to_vec())?;
                self.create_claim(&preimage, dummy_abs_fee, is_cooperative)?
            }
            SwapTxKind::Refund => self.create_refund(dummy_abs_fee, is_cooperative)?,
        };
        Ok(tx.vsize())
    }

    /// Broadcast transaction to the network.
    pub async fn broadcast<BC: BitcoinClient + ?Sized>(
        &self,
        signed_tx: &Transaction,
        bitcoin_client: &BC,
    ) -> Result<Txid, Error> {
        bitcoin_client.broadcast_tx(signed_tx).await
    }
}

impl SwapScriptCommon for BtcSwapScript {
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
    /// This is used to cooperatively settle a Submarine or Chain Swap.
    fn partial_sign(
        &self,
        keys: &Keypair,
        pub_nonce: &str,
        transaction_hash: &str,
    ) -> Result<(musig::PartialSignature, musig::PublicNonce), Error> {
        // The maker refuses cooperative spends of RGB HTLCs, and a key-path
        // spend it would co-sign carries no RGB commitment.
        self.ensure_not_rgb()?;

        // Step 1: Start with a Musig KeyAgg Cache

        let mut key_agg_cache = self.musig_keyagg_cache();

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

fn convert_pubkeys_for_musig(
    pubkeys: &[bitcoin::secp256k1::PublicKey; 2],
) -> [secp256k1_musig::PublicKey; 2] {
    [
        convert_public_key(pubkeys[0]),
        convert_public_key(pubkeys[1]),
    ]
}

fn convert_xonly_key(key: secp256k1_musig::XOnlyPublicKey) -> bitcoin::XOnlyPublicKey {
    bitcoin::XOnlyPublicKey::from_slice(&key.to_byte_array()[..]).expect("xonly key size matches")
}

pub(crate) fn convert_public_key(key: bitcoin::secp256k1::PublicKey) -> secp256k1_musig::PublicKey {
    secp256k1_musig::PublicKey::from_slice(&key.serialize()[..]).expect("public key size matches")
}

pub(crate) fn convert_keypair(keys: &bitcoin::secp256k1::Keypair) -> secp256k1_musig::Keypair {
    secp256k1_musig::Keypair::from_secret_bytes(keys.secret_bytes()).expect("keypair size matches")
}

pub(crate) fn convert_schnorr_signature(
    schnorr_sig: secp256k1_musig::schnorr::Signature,
) -> bitcoin::secp256k1::schnorr::Signature {
    bitcoin::secp256k1::schnorr::Signature::from_slice(schnorr_sig.as_byte_array())
        .expect("signature size matches")
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::hashes::Hash;
    use bitcoin::key::rand::rngs::OsRng;

    fn test_script(expected_amount: u64) -> BtcSwapScript {
        let secp = Secp256k1::new();
        let receiver = Keypair::new(&secp, &mut OsRng);
        let sender = Keypair::new(&secp, &mut OsRng);
        BtcSwapScript {
            swap_type: SwapType::Chain,
            side: Some(Side::Claim),
            funding_addrs: None,
            hashlock: hash160::Hash::all_zeros(),
            receiver_pubkey: PublicKey {
                compressed: true,
                inner: receiver.public_key(),
            },
            locktime: LockTime::from_height(200).unwrap(),
            sender_pubkey: PublicKey {
                compressed: true,
                inner: sender.public_key(),
            },
            expected_amount,
            rgb: None,
        }
    }

    fn output_to(script: &BtcSwapScript, network: BitcoinChain, sats: u64) -> TxOut {
        TxOut {
            value: Amount::from_sat(sats),
            script_pubkey: script.to_address(network).unwrap().script_pubkey(),
        }
    }

    #[macros::test_all]
    fn claims_require_the_exact_expected_amount() {
        let network = BitcoinChain::BitcoinRegtest;
        let script = test_script(10_000);
        let outpoint = OutPoint::new(Txid::all_zeros(), 0);

        assert!(script
            .select_utxo(
                vec![(outpoint, output_to(&script, network, 10_000))],
                network,
                None,
                SwapTxKind::Claim,
            )
            .unwrap()
            .is_some());

        // A short lockup must not produce a claim: broadcasting one publishes the
        // preimage, which is what lets the counterparty take our side of the swap.
        let error = script
            .select_utxo(
                vec![(outpoint, output_to(&script, network, 9_999))],
                network,
                None,
                SwapTxKind::Claim,
            )
            .unwrap_err();
        assert!(error.to_string().contains("Bitcoin swap amount mismatch"));
    }

    #[macros::test_all]
    fn refunds_accept_an_underpaid_htlc() {
        let network = BitcoinChain::BitcoinRegtest;
        let script = test_script(10_000);
        let outpoint = OutPoint::new(Txid::all_zeros(), 0);

        // No secret is at stake in a refund, and refusing would strand the funds.
        assert!(script
            .select_utxo(
                vec![(outpoint, output_to(&script, network, 9_999))],
                network,
                None,
                SwapTxKind::Refund,
            )
            .unwrap()
            .is_some());
    }

    #[macros::test_all]
    fn selection_skips_decoys_and_honours_the_expected_txid() {
        let network = BitcoinChain::BitcoinRegtest;
        let script = test_script(10_000);
        let txid = Txid::all_zeros();
        let other_txid = Txid::from_byte_array([1u8; 32]);

        // An output of the right value at the wrong script is not our HTLC.
        let decoy = TxOut {
            value: Amount::from_sat(10_000),
            script_pubkey: ScriptBuf::from_hex("0014000000000000000000000000000000000000dead")
                .unwrap(),
        };
        assert!(script
            .select_utxo(
                vec![(OutPoint::new(txid, 0), decoy)],
                network,
                None,
                SwapTxKind::Claim,
            )
            .unwrap()
            .is_none());

        // Right script and value, but from a transaction we did not ask for.
        assert!(script
            .select_utxo(
                vec![(
                    OutPoint::new(other_txid, 0),
                    output_to(&script, network, 10_000)
                )],
                network,
                Some(txid),
                SwapTxKind::Claim,
            )
            .unwrap()
            .is_none());
    }

    #[macros::test_all]
    fn a_matching_output_wins_over_an_earlier_mismatched_one() {
        let network = BitcoinChain::BitcoinRegtest;
        let script = test_script(10_000);
        let txid = Txid::all_zeros();

        let selected = script
            .select_utxo(
                vec![
                    (OutPoint::new(txid, 0), output_to(&script, network, 9_000)),
                    (OutPoint::new(txid, 1), output_to(&script, network, 10_000)),
                ],
                network,
                None,
                SwapTxKind::Claim,
            )
            .unwrap()
            .expect("the exact-amount output should be selected");
        assert_eq!(selected.0.vout, 1);
    }

    use crate::util::secrets::Preimage;
    use bitcoin::key::rand::thread_rng;
    use bitcoin::{CompressedPublicKey, Network, TxOut};

    const FUNDING_SAT: u64 = 100_000;
    const FEE_SAT: u64 = 500;

    fn p2wpkh_address(secp: &Secp256k1<bitcoin::secp256k1::All>) -> Address {
        let keypair = Keypair::new(secp, &mut thread_rng());
        Address::p2wpkh(&CompressedPublicKey(keypair.public_key()), Network::Bitcoin)
    }

    fn swap_tx_fixture(swap_type: SwapType, kind: SwapTxKind) -> (BtcSwapTx, Keypair, Preimage) {
        let secp = Secp256k1::new();
        let preimage = Preimage::random();
        let recvr_keypair = Keypair::new(&secp, &mut thread_rng());
        let sender_keypair = Keypair::new(&secp, &mut thread_rng());

        let swap_script = BtcSwapScript {
            swap_type,
            side: None,
            funding_addrs: None,
            hashlock: preimage.hash160,
            receiver_pubkey: PublicKey {
                compressed: true,
                inner: recvr_keypair.public_key(),
            },
            locktime: LockTime::from_height(200).unwrap(),
            sender_pubkey: PublicKey {
                compressed: true,
                inner: sender_keypair.public_key(),
            },
            expected_amount: FUNDING_SAT,
            rgb: None,
        };

        let utxo = (
            OutPoint::default(),
            TxOut {
                value: Amount::from_sat(FUNDING_SAT),
                script_pubkey: ScriptBuf::new(),
            },
        );

        let signing_keys = match kind {
            SwapTxKind::Claim => recvr_keypair,
            SwapTxKind::Refund => sender_keypair,
        };

        let swap_tx = BtcSwapTx {
            kind,
            swap_script,
            output_address: p2wpkh_address(&secp),
            additional_outputs: Vec::new(),
            utxos: vec![utxo],
        };

        (swap_tx, signing_keys, preimage)
    }

    /// The script-path signature in `tx`'s input `index`, checked against
    /// `keys` over the sighash of `leaf`.
    fn assert_script_path_signed(
        swap_tx: &BtcSwapTx,
        tx: &Transaction,
        index: usize,
        leaf: &ScriptBuf,
        keys: &Keypair,
    ) {
        let prevouts: Vec<&TxOut> = swap_tx.utxos.iter().map(|(_, out)| out).collect();
        let sighash = SighashCache::new(tx.clone())
            .taproot_script_spend_signature_hash(
                index,
                &Prevouts::All(&prevouts),
                TapLeafHash::from_script(leaf, LeafVersion::TapScript),
                TapSighashType::Default,
            )
            .unwrap();
        let witness = tx.input[index].witness.to_vec();
        let signature = bitcoin::secp256k1::schnorr::Signature::from_slice(&witness[0]).unwrap();
        Secp256k1::new()
            .verify_schnorr(
                &signature,
                &Message::from_digest(*sighash.as_byte_array()),
                &keys.x_only_public_key().0,
            )
            .unwrap();
    }

    #[macros::async_test_all]
    async fn script_path_spends_are_signed_through_the_spend_signer() {
        let (claim, keys, preimage) =
            swap_tx_fixture(SwapType::ReverseSubmarine, SwapTxKind::Claim);
        let signer = KeypairSigner::new(keys);
        let tx = claim
            .sign_claim_with(&signer, &preimage, Fee::Absolute(FEE_SAT), None)
            .await
            .unwrap();
        assert_script_path_signed(&claim, &tx, 0, &claim.swap_script.claim_script(), &keys);

        let (refund, keys, _) = swap_tx_fixture(SwapType::Submarine, SwapTxKind::Refund);
        let signer = KeypairSigner::new(keys);
        let tx = refund
            .sign_refund_with(&signer, Fee::Absolute(FEE_SAT), None)
            .await
            .unwrap();
        assert_script_path_signed(&refund, &tx, 0, &refund.swap_script.refund_script(), &keys);
    }

    #[macros::async_test_all]
    async fn a_script_path_signature_from_another_key_is_refused() {
        let (claim, _keys, preimage) =
            swap_tx_fixture(SwapType::ReverseSubmarine, SwapTxKind::Claim);
        struct WrongKey(KeypairSigner, Keypair);
        #[macros::async_trait]
        impl SpendSigner for WrongKey {
            fn public_key(&self) -> bitcoin::secp256k1::PublicKey {
                self.1.public_key()
            }
            async fn sign_schnorr(
                &self,
                sighash: [u8; 32],
            ) -> Result<bitcoin::secp256k1::schnorr::Signature, Error> {
                self.0.sign_schnorr(sighash).await
            }
            async fn musig_nonce(
                &self,
                session: &MusigSession,
            ) -> Result<musig::PublicNonce, Error> {
                self.0.musig_nonce(session).await
            }
            async fn musig_partial_sign(
                &self,
                session: &MusigSession,
                our_nonce: &musig::PublicNonce,
                their_nonce: &musig::PublicNonce,
            ) -> Result<musig::PartialSignature, Error> {
                self.0
                    .musig_partial_sign(session, our_nonce, their_nonce)
                    .await
            }
        }
        let secp = Secp256k1::new();
        let signer = WrongKey(
            KeypairSigner::new(Keypair::new(&secp, &mut thread_rng())),
            Keypair::new(&secp, &mut thread_rng()),
        );
        let err = claim
            .sign_claim_with(&signer, &preimage, Fee::Absolute(FEE_SAT), None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("invalid signature"), "{err}");
    }

    #[macros::test_all]
    fn test_claim_single_output() {
        let (swap_tx, _keys, preimage) =
            swap_tx_fixture(SwapType::ReverseSubmarine, SwapTxKind::Claim);

        let tx = swap_tx.create_claim(&preimage, FEE_SAT, false).unwrap();

        assert_eq!(tx.output.len(), 1);
        assert_eq!(tx.output[0].value.to_sat(), FUNDING_SAT - FEE_SAT);
        assert_eq!(
            tx.output[0].script_pubkey,
            swap_tx.output_address.script_pubkey()
        );
    }

    #[macros::test_all]
    fn test_claim_with_additional_outputs() {
        let (swap_tx, _keys, preimage) =
            swap_tx_fixture(SwapType::ReverseSubmarine, SwapTxKind::Claim);
        let secp = Secp256k1::new();

        let extra_address_1 = p2wpkh_address(&secp);
        let extra_address_2 = p2wpkh_address(&secp);

        let swap_tx = swap_tx.with_additional_outputs(vec![
            (extra_address_1.clone(), 800),
            (extra_address_2.clone(), 1_200),
        ]);

        let tx = swap_tx.create_claim(&preimage, FEE_SAT, false).unwrap();

        assert_eq!(tx.output.len(), 3);

        // Primary output keeps index 0 and receives the remainder.
        assert_eq!(
            tx.output[0].value.to_sat(),
            FUNDING_SAT - FEE_SAT - 800 - 1_200
        );
        assert_eq!(
            tx.output[0].script_pubkey,
            swap_tx.output_address.script_pubkey()
        );

        assert_eq!(tx.output[1].value.to_sat(), 800);
        assert_eq!(tx.output[1].script_pubkey, extra_address_1.script_pubkey());
        assert_eq!(tx.output[2].value.to_sat(), 1_200);
        assert_eq!(tx.output[2].script_pubkey, extra_address_2.script_pubkey());
    }

    #[macros::test_all]
    fn test_refund_with_additional_outputs() {
        let (swap_tx, _keys, _) = swap_tx_fixture(SwapType::Submarine, SwapTxKind::Refund);
        let secp = Secp256k1::new();

        let extra_address = p2wpkh_address(&secp);
        let swap_tx = swap_tx.with_additional_outputs(vec![(extra_address.clone(), 700)]);

        let tx = swap_tx.create_refund(FEE_SAT, false).unwrap();

        assert_eq!(tx.output.len(), 2);
        assert_eq!(tx.output[0].value.to_sat(), FUNDING_SAT - FEE_SAT - 700);
        assert_eq!(
            tx.output[0].script_pubkey,
            swap_tx.output_address.script_pubkey()
        );
        assert_eq!(tx.output[1].value.to_sat(), 700);
        assert_eq!(tx.output[1].script_pubkey, extra_address.script_pubkey());
    }

    #[macros::test_all]
    fn test_claim_additional_outputs_exceed_input() {
        let (swap_tx, _keys, preimage) =
            swap_tx_fixture(SwapType::ReverseSubmarine, SwapTxKind::Claim);
        let secp = Secp256k1::new();

        let extra_address = p2wpkh_address(&secp);
        let swap_tx = swap_tx.with_additional_outputs(vec![(extra_address, FUNDING_SAT)]);

        let err = swap_tx.create_claim(&preimage, FEE_SAT, false).unwrap_err();
        assert!(err.message().contains("less than fees"));
    }

    #[macros::test_all]
    fn test_additional_output_below_dust_rejected() {
        let (swap_tx, _keys, preimage) =
            swap_tx_fixture(SwapType::ReverseSubmarine, SwapTxKind::Claim);
        let secp = Secp256k1::new();

        for amount in [0, 1] {
            let err = swap_tx
                .clone()
                .with_additional_outputs(vec![(p2wpkh_address(&secp), amount)])
                .create_claim(&preimage, FEE_SAT, false)
                .unwrap_err();
            assert!(err.message().contains("dust"));
        }
    }

    #[macros::test_all]
    fn test_additional_output_at_dust_threshold_allowed() {
        let (swap_tx, _keys, preimage) =
            swap_tx_fixture(SwapType::ReverseSubmarine, SwapTxKind::Claim);
        let secp = Secp256k1::new();

        let extra_address = p2wpkh_address(&secp);
        let dust = extra_address.script_pubkey().minimal_non_dust().to_sat();
        let tx = swap_tx
            .with_additional_outputs(vec![(extra_address.clone(), dust)])
            .create_claim(&preimage, FEE_SAT, false)
            .unwrap();

        assert_eq!(tx.output.len(), 2);
        assert_eq!(tx.output[0].value.to_sat(), FUNDING_SAT - FEE_SAT - dust);
        assert_eq!(tx.output[1].value.to_sat(), dust);
    }

    #[macros::test_all]
    fn test_dust_primary_remainder_rejected() {
        let (swap_tx, _keys, preimage) =
            swap_tx_fixture(SwapType::ReverseSubmarine, SwapTxKind::Claim);
        let secp = Secp256k1::new();

        let err = swap_tx
            .with_additional_outputs(vec![(p2wpkh_address(&secp), FUNDING_SAT - FEE_SAT)])
            .create_claim(&preimage, FEE_SAT, false)
            .unwrap_err();
        assert!(err.message().contains("dust"));
    }

    #[macros::test_all]
    fn test_additional_outputs_overflow() {
        let (swap_tx, _keys, preimage) =
            swap_tx_fixture(SwapType::ReverseSubmarine, SwapTxKind::Claim);
        let secp = Secp256k1::new();

        let err = swap_tx
            .with_additional_outputs(vec![
                (p2wpkh_address(&secp), u64::MAX),
                (p2wpkh_address(&secp), 1),
            ])
            .create_claim(&preimage, FEE_SAT, false)
            .unwrap_err();
        assert!(err.message().contains("overflow"));
    }

    use crate::network::Chain;
    use crate::swaps::boltz::{ChainSwapDetails, CreateChainResponse, Leaf, SwapTree};

    fn public_key(keypair: &Keypair) -> PublicKey {
        PublicKey {
            compressed: true,
            inner: keypair.public_key(),
        }
    }

    fn chain_details(
        side: Side,
        preimage: &Preimage,
        our_keypair: &Keypair,
        server_keypair: &Keypair,
        timeout_block_height: u32,
    ) -> ChainSwapDetails {
        let (sender_pubkey, receiver_pubkey) = match side {
            Side::Lockup => (public_key(our_keypair), public_key(server_keypair)),
            Side::Claim => (public_key(server_keypair), public_key(our_keypair)),
        };
        let script = BtcSwapScript {
            swap_type: SwapType::Chain,
            side: Some(side),
            funding_addrs: None,
            hashlock: preimage.hash160,
            receiver_pubkey,
            locktime: LockTime::from_consensus(timeout_block_height),
            sender_pubkey,
            expected_amount: 10_000,
            rgb: None,
        };

        ChainSwapDetails {
            swap_tree: SwapTree {
                claim_leaf: Leaf {
                    output: script.claim_script().as_bytes().to_lower_hex_string(),
                    version: 0xc0,
                },
                refund_leaf: Leaf {
                    output: script.refund_script().as_bytes().to_lower_hex_string(),
                    version: 0xc0,
                },
            },
            lockup_address: script
                .to_address(BitcoinChain::BitcoinRegtest)
                .unwrap()
                .to_string(),
            server_public_key: public_key(server_keypair),
            timeout_block_height,
            amount: 10_000,
            blinding_key: None,
            refund_address: None,
            claim_address: None,
            bip21: None,
            asset_id: None,
            fee_asset_id: None,
            claim_fee_output: None,
        }
    }

    #[test]
    fn chain_response_rejects_hashlock_mismatch() {
        let secp = Secp256k1::new();
        let mut rng = thread_rng();
        let refund_keys = Keypair::new(&secp, &mut rng);
        let claim_keys = Keypair::new(&secp, &mut rng);
        let lockup_server_keys = Keypair::new(&secp, &mut rng);
        let claim_server_keys = Keypair::new(&secp, &mut rng);
        let preimage = Preimage::random();
        let response = CreateChainResponse {
            id: "test".to_string(),
            lockup_details: chain_details(
                Side::Lockup,
                &preimage,
                &refund_keys,
                &lockup_server_keys,
                200,
            ),
            claim_details: chain_details(
                Side::Claim,
                &preimage,
                &claim_keys,
                &claim_server_keys,
                300,
            ),
            swap_auth: None,
        };
        let chain = Chain::Bitcoin(BitcoinChain::BitcoinRegtest);

        response
            .validate(
                &public_key(&claim_keys),
                &public_key(&refund_keys),
                chain,
                chain,
                &preimage.sha256,
            )
            .unwrap();

        let wrong_preimage = Preimage::random();
        assert!(response
            .validate(
                &public_key(&claim_keys),
                &public_key(&refund_keys),
                chain,
                chain,
                &wrong_preimage.sha256,
            )
            .is_err());
    }

    #[test]
    fn chain_script_rejects_timeout_mismatch() {
        let secp = Secp256k1::new();
        let mut rng = thread_rng();
        let our_keys = Keypair::new(&secp, &mut rng);
        let server_keys = Keypair::new(&secp, &mut rng);
        let mut details = chain_details(
            Side::Claim,
            &Preimage::random(),
            &our_keys,
            &server_keys,
            200,
        );
        details.timeout_block_height += 1;

        assert!(
            BtcSwapScript::chain_from_swap_resp(Side::Claim, details, public_key(&our_keys))
                .is_err()
        );
    }

    #[test]
    fn chain_script_rejects_timestamp_timelock() {
        let secp = Secp256k1::new();
        let mut rng = thread_rng();
        let our_keys = Keypair::new(&secp, &mut rng);
        let server_keys = Keypair::new(&secp, &mut rng);
        let timestamp = 500_000_000;
        let details = chain_details(
            Side::Claim,
            &Preimage::random(),
            &our_keys,
            &server_keys,
            timestamp,
        );

        assert!(
            BtcSwapScript::chain_from_swap_resp(Side::Claim, details, public_key(&our_keys))
                .is_err()
        );
    }

    #[test]
    fn output_address_rejects_wrong_network() {
        let secp = Secp256k1::new();
        let keypair = Keypair::new(&secp, &mut thread_rng());
        let address = Address::p2tr(&secp, keypair.x_only_public_key().0, None, Network::Bitcoin);

        assert!(parse_output_address(&address.to_string(), BitcoinChain::BitcoinRegtest).is_err());
    }

    #[macros::async_test_all]
    async fn claim_rejects_preimage_hashlock_mismatch() {
        let secp = Secp256k1::new();
        let receiver_keys = Keypair::new(&secp, &mut thread_rng());
        let sender_keys = Keypair::new(&secp, &mut thread_rng());
        let expected_preimage = Preimage::random();
        let wrong_preimage = Preimage::random();
        let output_address = Address::p2tr(
            &secp,
            receiver_keys.x_only_public_key().0,
            None,
            Network::Regtest,
        );
        let tx = BtcSwapTx {
            kind: SwapTxKind::Claim,
            additional_outputs: Vec::new(),
            swap_script: BtcSwapScript {
                swap_type: SwapType::ReverseSubmarine,
                side: None,
                funding_addrs: None,
                hashlock: expected_preimage.hash160,
                receiver_pubkey: public_key(&receiver_keys),
                locktime: LockTime::from_consensus(200),
                sender_pubkey: public_key(&sender_keys),
                expected_amount: 0,
                rgb: None,
            },
            output_address,
            utxos: vec![(OutPoint::default(), TxOut::NULL)],
        };

        assert!(tx
            .sign_claim(&receiver_keys, &wrong_preimage, Fee::Absolute(1), None,)
            .await
            .is_err());
    }

    #[test]
    fn lockup_amount_validation_rejects_mismatch() {
        let secp = Secp256k1::new();
        let receiver_keys = Keypair::new(&secp, &mut thread_rng());
        let sender_keys = Keypair::new(&secp, &mut thread_rng());
        let tx = BtcSwapTx {
            kind: SwapTxKind::Claim,
            additional_outputs: Vec::new(),
            swap_script: BtcSwapScript {
                swap_type: SwapType::ReverseSubmarine,
                side: None,
                funding_addrs: None,
                hashlock: Preimage::random().hash160,
                receiver_pubkey: public_key(&receiver_keys),
                locktime: LockTime::from_height(200).unwrap(),
                sender_pubkey: public_key(&sender_keys),
                expected_amount: 10_000,
                rgb: None,
            },
            output_address: Address::p2tr(
                &secp,
                receiver_keys.x_only_public_key().0,
                None,
                Network::Regtest,
            ),
            utxos: vec![
                (
                    OutPoint::default(),
                    TxOut {
                        value: Amount::from_sat(10_000),
                        script_pubkey: ScriptBuf::new(),
                    },
                ),
                (
                    OutPoint::default(),
                    TxOut {
                        value: Amount::from_sat(1),
                        script_pubkey: ScriptBuf::new(),
                    },
                ),
            ],
        };

        tx.validate_lockup_amount(10_000).unwrap();
        assert!(tx.validate_lockup_amount(10_001).is_err());
    }

    struct StubBitcoinClient {
        utxos_error: Option<String>,
        tx: Option<Transaction>,
    }

    #[macros::async_trait]
    impl BitcoinClient for StubBitcoinClient {
        async fn get_address_balance(&self, _address: &Address) -> Result<(u64, i64), Error> {
            unreachable!()
        }

        async fn get_address_utxos(
            &self,
            _address: &Address,
        ) -> Result<Vec<(OutPoint, TxOut)>, Error> {
            match &self.utxos_error {
                Some(message) => Err(Error::Protocol(message.clone())),
                None => Ok(Vec::new()),
            }
        }

        async fn get_tx(&self, _txid: Txid) -> Result<Transaction, Error> {
            self.tx
                .clone()
                .ok_or(Error::Protocol("transaction not found".to_string()))
        }

        async fn broadcast_tx(&self, _signed_tx: &Transaction) -> Result<Txid, Error> {
            unreachable!()
        }

        async fn get_tip_height(&self) -> Result<u32, Error> {
            unreachable!()
        }

        async fn get_output_status(
            &self,
            _outpoint: &OutPoint,
            _script_pubkey: &bitcoin::Script,
        ) -> Result<Option<crate::network::OutputStatus>, Error> {
            unreachable!()
        }

        fn network(&self) -> BitcoinChain {
            BitcoinChain::Bitcoin
        }
    }

    #[macros::test_all]
    fn claim_with_utxo_checks_the_provided_utxo() {
        let network = BitcoinChain::Bitcoin;
        let client = StubBitcoinClient {
            utxos_error: None,
            tx: None,
        };
        let script = test_script(10_000);
        let claim_address = script.to_address(network).unwrap().to_string();
        let outpoint = OutPoint::new(Txid::from_byte_array([7u8; 32]), 0);
        let claim = |utxo| {
            BtcSwapTx::new_claim_with_utxo(script.clone(), claim_address.clone(), &client, utxo)
        };

        let tx = claim((outpoint, output_to(&script, network, 10_000))).unwrap();
        assert_eq!(
            tx.utxos,
            vec![(outpoint, output_to(&script, network, 10_000))]
        );

        for sats in [9_999, 10_001] {
            let error = claim((outpoint, output_to(&script, network, sats))).unwrap_err();
            assert!(error.to_string().contains("Bitcoin swap amount mismatch"));
        }

        let elsewhere = TxOut {
            value: Amount::from_sat(10_000),
            script_pubkey: ScriptBuf::new(),
        };
        let error = claim((outpoint, elsewhere)).unwrap_err();
        assert_eq!(
            error.message(),
            "Provided UTXO does not pay this swap's script"
        );
    }

    #[macros::test_all]
    fn refund_with_utxo_checks_every_provided_utxo() {
        let network = BitcoinChain::Bitcoin;
        let client = StubBitcoinClient {
            utxos_error: None,
            tx: None,
        };
        let script = test_script(10_000);
        let refund_address = script.to_address(network).unwrap().to_string();
        let first = (
            OutPoint::new(Txid::from_byte_array([7u8; 32]), 0),
            output_to(&script, network, 9_000),
        );
        let second = (
            OutPoint::new(Txid::from_byte_array([8u8; 32]), 1),
            output_to(&script, network, 500),
        );
        let refund = |utxos| {
            BtcSwapTx::new_refund_with_utxo(script.clone(), &refund_address, &client, utxos)
        };

        // Refunds recover whatever positive amount reached the HTLC.
        let tx = refund(vec![first.clone(), second.clone()]).unwrap();
        assert_eq!(tx.utxos, vec![first.clone(), second]);

        let elsewhere = (
            OutPoint::new(Txid::from_byte_array([9u8; 32]), 0),
            TxOut {
                value: Amount::from_sat(10_000),
                script_pubkey: ScriptBuf::new(),
            },
        );
        let error = refund(vec![first.clone(), elsewhere]).unwrap_err();
        assert_eq!(
            error.message(),
            "Provided UTXO does not pay this swap's script"
        );

        let empty = (first.0, output_to(&script, network, 0));
        let error = refund(vec![empty]).unwrap_err();
        assert!(error.to_string().contains("Bitcoin swap amount mismatch"));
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
        let (swap_tx, ..) = swap_tx_fixture(SwapType::ReverseSubmarine, SwapTxKind::Claim);
        let client = StubBitcoinClient {
            utxos_error: None,
            tx: None,
        };

        let err = swap_tx
            .swap_script
            .fetch_swap_utxo(None, &client, &unreachable_boltz(), "id", SwapTxKind::Claim)
            .await
            .unwrap_err();

        assert_eq!(err.message(), "No Bitcoin UTXO detected for this script");
    }

    #[macros::async_test_all]
    async fn claim_propagates_chain_client_error() {
        let (swap_tx, ..) = swap_tx_fixture(SwapType::ReverseSubmarine, SwapTxKind::Claim);
        let client = StubBitcoinClient {
            utxos_error: Some("electrum unavailable".to_string()),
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
    async fn a_refund_of_several_deposits_leaves_out_the_ones_already_spent() {
        let client = ConfirmingBitcoinClient {
            confirmed: true,
            other_output_first: false,
        };
        let deposits = (0..4)
            .map(|vout| {
                let output = TxOut {
                    value: Amount::from_sat(1_000),
                    script_pubkey: ScriptBuf::new(),
                };
                (OutPoint::new(Txid::all_zeros(), vout), output)
            })
            .collect();
        let left = unspent_outputs(&client, deposits).await.unwrap();
        assert_eq!(left.iter().map(|(o, _)| o.vout).collect::<Vec<_>>(), [0]);
    }

    struct ConfirmingBitcoinClient {
        confirmed: bool,
        other_output_first: bool,
    }

    #[macros::async_trait]
    impl BitcoinClient for ConfirmingBitcoinClient {
        async fn get_address_balance(&self, _address: &Address) -> Result<(u64, i64), Error> {
            unreachable!()
        }

        async fn get_address_utxos(
            &self,
            address: &Address,
        ) -> Result<Vec<(OutPoint, TxOut)>, Error> {
            Ok(vec![lockup_utxo(address)])
        }

        async fn get_confirmed_address_utxos(
            &self,
            address: &Address,
        ) -> Result<Vec<(OutPoint, TxOut)>, Error> {
            let mut utxos = Vec::new();
            if self.other_output_first {
                utxos.push((
                    OutPoint::new(Txid::all_zeros(), 1),
                    TxOut {
                        value: Amount::from_sat(546),
                        script_pubkey: address.script_pubkey(),
                    },
                ));
            }
            if self.confirmed {
                utxos.push(lockup_utxo(address));
            }
            Ok(utxos)
        }

        async fn get_tx(&self, _txid: Txid) -> Result<Transaction, Error> {
            unreachable!()
        }

        async fn broadcast_tx(&self, _signed_tx: &Transaction) -> Result<Txid, Error> {
            unreachable!()
        }

        async fn get_tip_height(&self) -> Result<u32, Error> {
            unreachable!()
        }

        async fn get_output_status(
            &self,
            outpoint: &OutPoint,
            _script_pubkey: &bitcoin::Script,
        ) -> Result<Option<crate::network::OutputStatus>, Error> {
            use crate::network::OutputSpend;
            Ok(Some(crate::network::OutputStatus {
                block_height: (outpoint.vout != 3).then_some(1),
                spend: match outpoint.vout {
                    0 | 3 => OutputSpend::Unspent,
                    1 => OutputSpend::SpentUnconfirmed,
                    _ => OutputSpend::SpentConfirmed,
                },
            }))
        }

        fn network(&self) -> BitcoinChain {
            BitcoinChain::Bitcoin
        }
    }

    fn lockup_utxo(address: &Address) -> (OutPoint, TxOut) {
        (
            OutPoint::default(),
            TxOut {
                value: Amount::from_sat(FUNDING_SAT),
                script_pubkey: address.script_pubkey(),
            },
        )
    }

    #[macros::async_test_all]
    async fn confirmed_claim_waits_for_a_confirmed_lockup() {
        let (swap_tx, ..) = swap_tx_fixture(SwapType::ReverseSubmarine, SwapTxKind::Claim);
        let claim_address = swap_tx
            .swap_script
            .to_address(BitcoinChain::Bitcoin)
            .unwrap()
            .to_string();

        let err = BtcSwapTx::new_claim_confirmed(
            swap_tx.swap_script.clone(),
            claim_address.clone(),
            &ConfirmingBitcoinClient {
                confirmed: false,
                other_output_first: false,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.message(),
            "Bitcoin lockup not yet confirmed for this script"
        );

        let claim = BtcSwapTx::new_claim_confirmed(
            swap_tx.swap_script,
            claim_address,
            &ConfirmingBitcoinClient {
                confirmed: true,
                other_output_first: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(claim.utxos.len(), 1);
    }

    #[macros::async_test_all]
    async fn confirmed_claim_picks_the_output_with_the_swap_amount() {
        let (swap_tx, ..) = swap_tx_fixture(SwapType::ReverseSubmarine, SwapTxKind::Claim);
        let claim_address = swap_tx
            .swap_script
            .to_address(BitcoinChain::Bitcoin)
            .unwrap()
            .to_string();

        let claim = BtcSwapTx::new_claim_confirmed(
            swap_tx.swap_script,
            claim_address,
            &ConfirmingBitcoinClient {
                confirmed: true,
                other_output_first: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(claim.utxos.len(), 1);
        assert_eq!(claim.utxos[0].1.value, Amount::from_sat(FUNDING_SAT));
    }

    fn lockup_tx_paying(script_pubkey: ScriptBuf) -> Transaction {
        Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn::default()],
            output: vec![TxOut {
                value: Amount::from_sat(FUNDING_SAT),
                script_pubkey,
            }],
        }
    }

    fn swap_lockup_tx(swap_script: &BtcSwapScript) -> Transaction {
        lockup_tx_paying(
            swap_script
                .to_address(BitcoinChain::Bitcoin)
                .unwrap()
                .script_pubkey(),
        )
    }

    #[macros::async_test_all]
    async fn refund_accepts_boltz_lockup_confirmed_by_chain_client() {
        let (swap_tx, ..) = swap_tx_fixture(SwapType::Submarine, SwapTxKind::Refund);
        let boltz_tx = swap_lockup_tx(&swap_tx.swap_script);
        let client = StubBitcoinClient {
            utxos_error: None,
            tx: Some(boltz_tx.clone()),
        };

        let (outpoint, txout) = swap_tx
            .swap_script
            .confirm_lockup_tx(&boltz_tx, &client)
            .await
            .unwrap();

        assert_eq!(outpoint, OutPoint::new(boltz_tx.compute_txid(), 0));
        assert_eq!(txout, boltz_tx.output[0]);
    }

    #[macros::async_test_all]
    async fn refund_rejects_boltz_lockup_unknown_to_chain_client() {
        let (swap_tx, ..) = swap_tx_fixture(SwapType::Submarine, SwapTxKind::Refund);
        let boltz_tx = swap_lockup_tx(&swap_tx.swap_script);
        let client = StubBitcoinClient {
            utxos_error: None,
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
        let boltz_tx = swap_lockup_tx(&swap_tx.swap_script);
        let mut other_tx = boltz_tx.clone();
        other_tx.output[0].value = Amount::from_sat(FUNDING_SAT + 1);
        let client = StubBitcoinClient {
            utxos_error: None,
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
        let boltz_tx = lockup_tx_paying(ScriptBuf::new());
        let client = StubBitcoinClient {
            utxos_error: None,
            tx: Some(boltz_tx.clone()),
        };

        let err = swap_tx
            .swap_script
            .confirm_lockup_tx(&boltz_tx, &client)
            .await
            .unwrap_err();

        assert_eq!(err.message(), "No Bitcoin UTXO detected for this script");
    }
}
