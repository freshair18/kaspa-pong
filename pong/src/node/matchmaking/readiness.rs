use super::AcceptedClaim;
use crate::{
    engine::{Funding, Result, build, transaction_mass},
    reusable::fund,
};
use argent_runtime::TxContext;
use kaspa_consensus_core::{
    Hash,
    tx::{Transaction, TransactionOutpoint},
};
use secp256k1::{Keypair, Message, SECP256K1, XOnlyPublicKey, schnorr::Signature};

/// At ten DAA per second this is about thirty seconds.
pub const READY_WINDOW_DAA: u64 = 300;
pub(super) const READY_PREFIX: &[u8] = b"KASLREADY\x02";
const BODY_LEN: usize = 32 + 4 + 32 + 32 + 8;

/// An explicit, short-lived readiness declaration for one proposed start.
/// Each declaration carries its signer’s authorization for the exact wager release.
#[derive(Clone, Copy)]
pub struct Ready {
    claim: TransactionOutpoint,
    proposal: Hash,
    player: XOnlyPublicKey,
    issued: u64,
    signature: Signature,
    pub(super) release_signature: [u8; 64],
}

impl Ready {
    pub fn sign(claim: &AcceptedClaim, proposal: Hash, player: &Keypair, daa: u64) -> Result<Self> {
        let public = player.x_only_public_key().0;
        if (public != claim.host && public != claim.guest) || daa >= claim.expiry {
            return Err("only players in an unexpired reservation can declare readiness".into());
        }
        let outpoint = claim.outpoint();
        let release_signature = claim.release_signature(player);
        let signature = player.sign_schnorr(Self::message(&claim.network, outpoint, proposal, public, daa, &release_signature));
        Ok(Self { claim: outpoint, proposal, player: public, issued: daa, signature, release_signature })
    }

    pub fn claim_outpoint(&self) -> TransactionOutpoint {
        self.claim
    }

    pub fn player(&self) -> XOnlyPublicKey {
        self.player
    }

    pub fn issued(&self) -> u64 {
        self.issued
    }

    pub fn payload(&self) -> Vec<u8> {
        let mut bytes = READY_PREFIX.to_vec();
        bytes.extend(self.claim.transaction_id.as_bytes());
        bytes.extend(self.claim.index.to_le_bytes());
        bytes.extend(self.proposal.as_bytes());
        bytes.extend(self.player.serialize());
        bytes.extend(self.issued.to_le_bytes());
        bytes.extend(self.release_signature);
        bytes.extend(self.signature.as_ref());
        bytes
    }

    pub fn from_payload(network: &str, payload: &[u8]) -> Result<Self> {
        let data = payload.strip_prefix(READY_PREFIX).ok_or("missing readiness data")?;
        if data.len() != BODY_LEN + 128 {
            return Err("invalid readiness payload length".into());
        }
        let claim = TransactionOutpoint::new(Hash::from_bytes(data[..32].try_into()?), u32::from_le_bytes(data[32..36].try_into()?));
        let proposal = Hash::from_bytes(data[36..68].try_into()?);
        let player = XOnlyPublicKey::from_slice(&data[68..100])?;
        let issued = u64::from_le_bytes(data[100..BODY_LEN].try_into()?);
        let release_signature = data[BODY_LEN..BODY_LEN + 64].try_into()?;
        let signature = Signature::from_slice(&data[BODY_LEN + 64..])?;
        SECP256K1.verify_schnorr(&signature, &Self::message(network, claim, proposal, player, issued, &release_signature), &player)?;
        Ok(Self { claim, proposal, player, issued, signature, release_signature })
    }

    pub fn publish(&self, key: &Keypair, coins: &[Funding], fee: u64) -> Result<Transaction> {
        if key.x_only_public_key().0 != self.player {
            return Err("readiness must be published by its signer".into());
        }
        let ctx = fund(TxContext::new().payload(self.payload()), coins, key, fee)?;
        let tx = build(super::runtime()?, &ctx)?;
        if tx.outputs.is_empty() {
            return Err("readiness needs a funding coin with change".into());
        }
        transaction_mass(&tx)?;
        Ok(tx)
    }

    pub fn active(&self, claim: &AcceptedClaim, proposal: Hash, daa: u64) -> bool {
        daa < claim.expiry
            && (self.player == claim.host || self.player == claim.guest)
            && self.matches(&claim.network, claim.outpoint(), proposal, daa)
    }

    /// Require both keys to be ready for the same reservation and exact start.
    pub fn both_ready(claim: &AcceptedClaim, proposal: Hash, first: &Self, second: &Self, daa: u64) -> bool {
        daa < claim.expiry
            && ((first.player == claim.host && second.player == claim.guest)
                || (first.player == claim.guest && second.player == claim.host))
            && first.matches(&claim.network, claim.outpoint(), proposal, daa)
            && second.matches(&claim.network, claim.outpoint(), proposal, daa)
    }

    fn matches(&self, network: &str, claim: TransactionOutpoint, proposal: Hash, daa: u64) -> bool {
        self.claim == claim
            && self.proposal == proposal
            && daa.checked_sub(self.issued).is_some_and(|age| age < READY_WINDOW_DAA)
            && SECP256K1
                .verify_schnorr(
                    &self.signature,
                    &Self::message(network, claim, proposal, self.player, self.issued, &self.release_signature),
                    &self.player,
                )
                .is_ok()
    }

    fn message(
        network: &str,
        claim: TransactionOutpoint,
        proposal: Hash,
        player: XOnlyPublicKey,
        daa: u64,
        release_signature: &[u8; 64],
    ) -> Message {
        let digest = blake2b_simd::Params::new()
            .hash_length(32)
            .to_state()
            .update(b"KaspaPong/")
            .update(network.as_bytes())
            .update(b"/ready/v2\0")
            .update(claim.transaction_id.as_bytes().as_ref())
            .update(&claim.index.to_le_bytes())
            .update(proposal.as_bytes().as_ref())
            .update(&player.serialize())
            .update(&daa.to_le_bytes())
            .update(release_signature)
            .finalize();
        Message::from_digest(digest.as_bytes().try_into().unwrap())
    }
}
