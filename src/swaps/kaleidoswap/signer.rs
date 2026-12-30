//! The keys a swap needs, injected by the caller.

use bitcoin::secp256k1::{schnorr, PublicKey};
use secp256k1_musig::musig;

use crate::error::Error;
use crate::network::Network;
use crate::swaps::signing;
use crate::swaps::signing::{MusigNonces, MusigSession, SpendSigner};
use crate::util::secrets::{Preimage, SwapMasterKey};

use super::errors::{SwapError, SwapErrorCode};

/// Holds the per-swap keys, one per store index, and signs with them. The
/// SDK asks for public keys, preimages and signatures, never for a secret key,
/// so an implementation can keep its keys in a hardware wallet, an enclave or
/// a remote service. [`MnemonicSigner`] is the in-memory implementation.
///
/// A signer sees a sighash, not the transaction behind it: what it signs is
/// what the SDK host built, so it trusts that host as much as it would a
/// wallet asking it to sign.
///
/// The cooperative claim and refund are MuSig2 key-path spends with the maker.
/// Their secret nonce stays with the signer: `musig_nonce` generates and keeps
/// it, and `musig_partial_sign` spends it on one partial signature and forgets
/// it. A signer must never sign twice with one nonce, and must never accept a
/// nonce from outside: either reveals the key.
#[macros::async_trait]
pub trait SwapSigner: Send + Sync {
    /// The public key of swap `index`.
    async fn public_key(&self, index: u64) -> Result<PublicKey, SwapError>;
    /// The preimage of swap `index`. A reverse swap uses it mixed with random
    /// bytes kept on the swap's record ([`SwapState::preimage_salt`](super::record::SwapState::preimage_salt)); the
    /// SHA-256 of the result goes into the swap, and the result itself is
    /// revealed only by the claim.
    async fn derive_preimage(&self, index: u64) -> Result<Preimage, SwapError>;
    /// A BIP340 signature by the untweaked key of swap `index` over a Taproot
    /// script-path sighash: the claim or refund when the maker does not
    /// cooperate.
    async fn sign_schnorr(
        &self,
        index: u64,
        sighash: [u8; 32],
    ) -> Result<schnorr::Signature, SwapError>;
    /// Starts a cooperative key-path signature: generates and keeps a fresh
    /// secret nonce for `session` and returns its public nonce.
    async fn musig_nonce(
        &self,
        index: u64,
        session: &MusigSession,
    ) -> Result<musig::PublicNonce, SwapError>;
    /// Finishes it: signs `session` with the secret nonce behind `our_nonce`
    /// and the maker's `their_nonce`, then forgets the secret nonce. A nonce
    /// this signer did not hand out, or already used, is an error.
    async fn musig_partial_sign(
        &self,
        index: u64,
        session: &MusigSession,
        our_nonce: &musig::PublicNonce,
        their_nonce: &musig::PublicNonce,
    ) -> Result<musig::PartialSignature, SwapError>;
}

/// One swap's key, as the claim and refund builders see it.
pub(super) struct IndexedSigner<'a> {
    signer: &'a dyn SwapSigner,
    pub(super) index: u64,
    pubkey: PublicKey,
}

impl<'a> IndexedSigner<'a> {
    pub(super) async fn new(signer: &'a dyn SwapSigner, index: u64) -> Result<Self, SwapError> {
        let pubkey = signer.public_key(index).await?;
        Ok(Self {
            signer,
            index,
            pubkey,
        })
    }
}

pub(super) fn signer_error(e: SwapError) -> Error {
    Error::Signer(Box::new(e))
}

#[macros::async_trait]
impl SpendSigner for IndexedSigner<'_> {
    fn public_key(&self) -> PublicKey {
        self.pubkey
    }
    async fn sign_schnorr(&self, sighash: [u8; 32]) -> Result<schnorr::Signature, Error> {
        self.signer
            .sign_schnorr(self.index, sighash)
            .await
            .map_err(signer_error)
    }
    async fn musig_nonce(&self, session: &MusigSession) -> Result<musig::PublicNonce, Error> {
        self.signer
            .musig_nonce(self.index, session)
            .await
            .map_err(signer_error)
    }
    async fn musig_partial_sign(
        &self,
        session: &MusigSession,
        our_nonce: &musig::PublicNonce,
        their_nonce: &musig::PublicNonce,
    ) -> Result<musig::PartialSignature, Error> {
        self.signer
            .musig_partial_sign(self.index, session, our_nonce, their_nonce)
            .await
            .map_err(signer_error)
    }
}

/// A [`SwapSigner`] over a [`SwapMasterKey`] held in memory.
pub struct MnemonicSigner {
    master: SwapMasterKey,
    nonces: MusigNonces,
}

impl MnemonicSigner {
    pub fn new(master: SwapMasterKey) -> Self {
        Self {
            master,
            nonces: MusigNonces::new(),
        }
    }

    fn keys(&self, index: u64) -> Result<bitcoin::secp256k1::Keypair, SwapError> {
        self.master
            .derive_swapkey(index)
            .map_err(|e| SwapError::from_core(e, None))
    }

    pub fn from_swap_mnemonic(
        mnemonic: &str,
        passphrase: Option<&str>,
        network: Network,
    ) -> Result<Self, SwapError> {
        let master = SwapMasterKey::from_mnemonic(mnemonic, passphrase, network)
            .map_err(|e| SwapError::from_core(e, None))?;
        Ok(Self::new(master))
    }
}

#[macros::async_trait]
impl SwapSigner for MnemonicSigner {
    async fn public_key(&self, index: u64) -> Result<PublicKey, SwapError> {
        Ok(self.keys(index)?.public_key())
    }
    async fn derive_preimage(&self, index: u64) -> Result<Preimage, SwapError> {
        Ok(Preimage::from_swap_key(&self.keys(index)?))
    }
    async fn sign_schnorr(
        &self,
        index: u64,
        sighash: [u8; 32],
    ) -> Result<schnorr::Signature, SwapError> {
        Ok(signing::sign_schnorr(&self.keys(index)?, sighash))
    }
    async fn musig_nonce(
        &self,
        index: u64,
        session: &MusigSession,
    ) -> Result<musig::PublicNonce, SwapError> {
        self.nonces
            .generate(&self.keys(index)?, session)
            .map_err(|e| SwapError::from_core(e, None))
    }
    async fn musig_partial_sign(
        &self,
        index: u64,
        session: &MusigSession,
        our_nonce: &musig::PublicNonce,
        their_nonce: &musig::PublicNonce,
    ) -> Result<musig::PartialSignature, SwapError> {
        self.nonces
            .sign(&self.keys(index)?, session, our_nonce, their_nonce)
            .map_err(|e| SwapError::from_core(e, None))
    }
}

/// Domain of the tagged hash that mixes [`SwapState::preimage_salt`] into a
/// reverse swap's preimage.
const PREIMAGE_SALT_DOMAIN: &[u8] = b"kaleidoswap/reverse-preimage/v1";

/// The preimage a swap on `index` uses: the signer's, mixed with `salt` when
/// the record has one.
pub(super) async fn swap_preimage(
    signer: &dyn SwapSigner,
    index: u64,
    salt: Option<&str>,
) -> Result<Preimage, SwapError> {
    let base = signer.derive_preimage(index).await?;
    let Some(salt) = salt else {
        return Ok(base);
    };
    let salt = <[u8; 32] as bitcoin::hex::FromHex>::from_hex(salt).map_err(|e| {
        SwapError::new(
            SwapErrorCode::StoreFailed,
            format!("the record's preimage salt is unreadable: {e}"),
        )
    })?;
    base.mixed_with(PREIMAGE_SALT_DOMAIN, &salt)
        .map_err(|e| SwapError::from_core(e, None))
}
