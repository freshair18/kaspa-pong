use super::PublicOffer;
use crate::node::tracker::AcceptedTx;
use crate::{
    engine::{Cell, Funding, Result, State, accepted_cell, build, p2pk, pubkey, sign, transaction_mass},
    reusable::fund,
};
use argent_runtime::{Artifact, EntryCall, TxBuilder, TxContext, args, state};
use kaspa_consensus_core::{
    constants::TX_VERSION_TOCCATA,
    tx::{CovenantBinding, MutableTransaction, Transaction, TransactionInput, TransactionOutpoint, TransactionOutput},
};
use secp256k1::{Keypair, XOnlyPublicKey};
use std::sync::OnceLock;

// Both signatures commit to one fee. This covers a one-input release at
// the default relay rate with room for the covenant witness.
pub const RELEASE_FEE: u64 = 1_000_000;
const RELEASE_PAYLOAD: &[u8] = b"KASLPLAY\x01";
const CLAIM_PREFIX: &[u8] = b"KASLCL\x01";
const ARTIFACT: &str = include_str!("../../../artifacts/matchmaking/artifact.json");

pub fn runtime() -> Result<&'static TxBuilder<'static>> {
    static ARTIFACT_CACHE: OnceLock<std::result::Result<Artifact, String>> = OnceLock::new();
    static BUILDER: OnceLock<std::result::Result<TxBuilder<'static>, String>> = OnceLock::new();
    let artifact = ARTIFACT_CACHE.get_or_init(|| serde_json::from_str(ARTIFACT).map_err(|e| e.to_string()));
    let artifact = artifact.as_ref().map_err(Clone::clone)?;
    Ok(BUILDER.get_or_init(|| TxBuilder::new(artifact).map_err(|e| e.to_string())).as_ref().map_err(Clone::clone)?)
}

impl PublicOffer {
    pub(super) fn wager(&self) -> Result<u64> {
        Ok(u64::from(self.terms()?.stake_kas) * 100_000_000)
    }

    pub(super) fn state(&self) -> Result<State> {
        Ok(state! {
            host: self.host.serialize().to_vec(),
            tag: self.tag.to_vec(),
            wager: i64::try_from(self.wager()?)?,
            expiry: i64::try_from(self.expiry_daa)?,
        })
    }

    pub fn publish(&self, key: &Keypair, marker: u64, funding: &[Funding], fee: u64) -> Result<Transaction> {
        if key.x_only_public_key().0 != self.host || marker == 0 {
            return Err("offer publication needs the host key and a nonzero refundable output".into());
        }
        let ctx =
            TxContext::new().actor_genesis_output(0, "launch::offer", "PublicOffer", self.state()?, marker).payload(self.payload());
        let spend = marker.checked_add(fee).ok_or("offer funding overflow")?;
        build_checked(&fund(ctx, funding, key, spend)?)
    }
}

#[derive(Clone)]
pub struct LiveOffer(pub(super) Cell<PublicOffer>);

impl LiveOffer {
    /// Verify that the transaction actually committed to the signed terms.
    /// The caller must check that the returned outpoint remains unspent.
    pub fn from_accepted(network: &str, record: &AcceptedTx, daa: u64) -> Result<Self> {
        let tx = &record.tx;
        let offer = PublicOffer::from_payload(network, &tx.payload, daa)?;
        if record
            .inputs
            .first()
            .is_none_or(|input| input.covenant_id.is_some() || input.script_public_key != p2pk(&offer.host.serialize()))
        {
            return Err("public offer was not funded by its host".into());
        }
        let output = tx.outputs.first().ok_or("public offer has no output")?;
        let binding = output.covenant.ok_or("public offer has no covenant binding")?;
        if output.value == 0 || binding.authorizing_input != 0 {
            return Err("invalid public offer output".into());
        }
        let expected = runtime()?.covenant_utxo("PublicOffer", offer.state()?, output.value, daa, false, Some(binding.covenant_id))?;
        let cell = accepted_cell(tx, 0, daa, offer);
        if cell.utxo != expected {
            return Err("public offer output does not match its signed announcement".into());
        }
        Ok(Self(cell))
    }

    pub fn cell(&self) -> &Cell<PublicOffer> {
        &self.0
    }

    pub fn claim(&self, key: &Keypair, current_daa: u64, funding: &[Funding], fee: u64) -> Result<Transaction> {
        let cell = &self.0;
        let offer = &cell.state;
        let guest = key.x_only_public_key().0;
        if guest == offer.host || current_daa >= offer.expiry_daa {
            return Err("cannot claim this expired or self-authored offer".into());
        }
        let guest_key = guest.serialize().to_vec();
        let payload = [CLAIM_PREFIX, &guest_key].concat();
        let mut state = offer.state()?;
        state.insert("guest".into(), argent_runtime::ArtifactValue::Bytes(guest_key.clone()));
        let args = EntryCall::new("claim").args_with(move |tx, i| args![guest_key.clone(), sign(tx, i, key)]);
        let id = cell.utxo.covenant_id.ok_or("offer has no covenant ID")?;
        let wager = offer.wager()?;
        let ctx = TxContext::new()
            .actor_input("PublicOffer", offer.state()?, args, cell.outpoint, cell.utxo.clone(), 0)
            .actor_output("PublicClaim", state, CovenantBinding::new(0, id), wager)
            .output(p2pk(&offer.host.serialize()), None, cell.utxo.amount)
            .payload(payload);
        let spend = wager.checked_add(fee).ok_or("claim funding overflow")?;
        build_checked(&fund(ctx, funding, key, spend)?)
    }

    pub fn withdraw(&self, host: &Keypair, fee: u64) -> Result<Transaction> {
        let cell = &self.0;
        if host.x_only_public_key().0 != cell.state.host {
            return Err("only the host can withdraw the offer".into());
        }
        let amount = cell.utxo.amount.checked_sub(fee).filter(|&v| v > 0).ok_or("fee must leave a positive refund")?;
        let fee = i64::try_from(fee)?;
        let args = EntryCall::new("withdraw").args_with(move |tx, i| args![sign(tx, i, host), fee]);
        let ctx = TxContext::new().actor_input("PublicOffer", cell.state.state()?, args, cell.outpoint, cell.utxo.clone(), 0).output(
            p2pk(&pubkey(host)),
            None,
            amount,
        );
        build_checked(&ctx)
    }

    pub fn accepted_claim(&self, tx: &Transaction, daa: u64) -> Result<AcceptedClaim> {
        let guest = XOnlyPublicKey::from_slice(tx.payload.strip_prefix(CLAIM_PREFIX).ok_or("missing public claim data")?)?;
        let offer = &self.0;
        let output = tx.outputs.first().ok_or("claim has no output")?;
        if tx.inputs.first().map(|input| input.previous_outpoint) != Some(offer.outpoint)
            || output.covenant.map(|binding| binding.covenant_id) != offer.utxo.covenant_id
            || output.value != offer.state.wager()?
        {
            return Err("transaction does not claim this offer".into());
        }
        let mut state = offer.state.state()?;
        state.insert("guest".into(), argent_runtime::ArtifactValue::Bytes(guest.serialize().to_vec()));
        let expected = runtime()?.covenant_utxo("PublicClaim", state.clone(), output.value, daa, false, offer.utxo.covenant_id)?;
        let cell = accepted_cell(tx, 0, daa, state);
        if cell.utxo != expected {
            return Err("claim output does not commit to this guest and offer".into());
        }
        Ok(AcceptedClaim {
            network: offer.state.network.clone(),
            cell,
            offer: offer.outpoint,
            host: offer.state.host(),
            guest,
            expiry: offer.state.expiry_daa,
            tag: offer.state.tag,
        })
    }
}

#[derive(Clone)]
pub struct AcceptedClaim {
    pub(super) network: String,
    pub(super) offer: TransactionOutpoint,
    pub(super) cell: Cell<State>,
    pub(super) host: XOnlyPublicKey,
    pub(super) guest: XOnlyPublicKey,
    pub(super) expiry: u64,
    pub(super) tag: [u8; 8],
}

impl AcceptedClaim {
    pub fn offer_outpoint(&self) -> TransactionOutpoint {
        self.offer
    }

    pub fn host(&self) -> XOnlyPublicKey {
        self.host
    }

    pub fn guest(&self) -> XOnlyPublicKey {
        self.guest
    }

    fn release_output(&self) -> TransactionOutput {
        TransactionOutput::new(self.cell.utxo.amount - RELEASE_FEE, p2pk(&self.guest.serialize()))
    }

    fn unsigned_release(&self) -> MutableTransaction<Transaction> {
        let tx = Transaction::new(
            TX_VERSION_TOCCATA,
            vec![TransactionInput::new_with_compute_budget(self.outpoint(), vec![], 0, 0)],
            vec![self.release_output()],
            0,
            Default::default(),
            0,
            RELEASE_PAYLOAD.to_vec(),
        );
        MutableTransaction::with_entries(tx, vec![self.cell.utxo.clone()])
    }

    pub(super) fn release_signature(&self, key: &Keypair) -> [u8; 64] {
        let signature = sign(&self.unsigned_release(), 0, key);
        signature[..64].try_into().expect("Schnorr signature length")
    }

    pub fn release_outpoint(&self) -> TransactionOutpoint {
        TransactionOutpoint::new(self.unsigned_release().tx.id(), 0)
    }

    pub fn readiness_round(&self) -> kaspa_consensus_core::Hash {
        self.release_outpoint().transaction_id
    }

    pub(super) fn release(&self, host: [u8; 64], guest: [u8; 64]) -> Result<Transaction> {
        let output = self.release_output();
        let encode = |signature: [u8; 64]| [signature.as_slice(), &[1]].concat();
        let args = EntryCall::new("commit").args(args![encode(host), encode(guest)]);
        let ctx = TxContext::new()
            .actor_input("PublicClaim", self.cell.state.clone(), args, self.outpoint(), self.cell.utxo.clone(), 0)
            .output(output.script_public_key, None, output.value)
            .payload(RELEASE_PAYLOAD.to_vec());
        let tx = build_checked(&ctx)?;
        if tx.id() != self.release_outpoint().transaction_id {
            return Err("public wager release differs from the signed transaction".into());
        }
        Ok(tx)
    }

    pub fn expiry_daa(&self) -> u64 {
        self.expiry
    }

    pub fn outpoint(&self) -> TransactionOutpoint {
        self.cell.outpoint
    }

    pub async fn is_live(&self, node: &crate::node::rpc::Node) -> Result<bool> {
        let coins = node.utxos(std::slice::from_ref(&self.cell.utxo.script_public_key)).await?;
        Ok(coins.iter().any(|coin| coin.outpoint == self.cell.outpoint && coin.utxo == self.cell.utxo))
    }

    pub fn refund(&self, key: &Keypair, current_daa: u64, fee: u64) -> Result<Transaction> {
        if key.x_only_public_key().0 != self.guest || current_daa < self.expiry {
            return Err("only the guest can refund the stake after expiry".into());
        }
        let amount = self.cell.utxo.amount.checked_sub(fee).filter(|&v| v > 0).ok_or("fee must leave a positive refund")?;
        let fee = i64::try_from(fee)?;
        let sequence = self.expiry.saturating_sub(self.cell.utxo.block_daa_score);
        let args = EntryCall::new("refund").args_with(move |tx, i| args![sign(tx, i, key), fee]);
        let ctx = TxContext::new()
            .actor_input("PublicClaim", self.cell.state.clone(), args, self.cell.outpoint, self.cell.utxo.clone(), sequence)
            .output(p2pk(&pubkey(key)), None, amount);
        build_checked(&ctx)
    }
}

fn build_checked(ctx: &TxContext<'_>) -> Result<Transaction> {
    let tx = build(runtime()?, ctx)?;
    transaction_mass(&tx)?;
    Ok(tx)
}
