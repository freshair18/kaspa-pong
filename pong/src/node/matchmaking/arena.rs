//! Replay accepted blocks into a verified arena. Rebuild from the corrected
//! chain after a reorg so an orphaned claim cannot keep its seat.
use super::{AcceptedClaim, HEADER, LiveOffer, MAX_OFFER_LIFETIME_DAA, READY_WINDOW_DAA, Ready, readiness::READY_PREFIX};
use crate::{
    engine::Result,
    node::{rpc::Node, tracker::ChainBlock},
};
use kaspa_consensus_core::{
    Hash,
    tx::{Transaction, TransactionOutpoint},
};
use secp256k1::XOnlyPublicKey;
use std::collections::HashMap;

#[derive(Default)]
pub struct Arena {
    offers: HashMap<TransactionOutpoint, LiveOffer>,
    spends: HashMap<TransactionOutpoint, Hash>,
    claims: HashMap<TransactionOutpoint, AcceptedClaim>,
    activations: HashMap<TransactionOutpoint, Activation>,
    readiness: HashMap<(TransactionOutpoint, XOnlyPublicKey), Ready>,
}

#[derive(Clone)]
pub struct Activation {
    pub claim: AcceptedClaim,
    pub deadline: u64,
}

impl Activation {
    pub fn tag(&self) -> [u8; 8] {
        let mut tag = self.claim.tag;
        // Preserve the encoded terms and use a separate tag from the offer's display code.
        tag[3..].copy_from_slice(&self.claim.release_outpoint().transaction_id.as_bytes()[..5]);
        tag
    }
}

#[derive(Clone)]
pub struct ArenaWatch {
    network: String,
    blocks: Vec<ChainBlock>,
    head: Hash,
    daa: u64,
}

impl ArenaWatch {
    /// Follow newly accepted transactions while a separate worker fills the older window.
    pub async fn follow_tip(node: &Node) -> Result<Self> {
        let head = node.accepted_cursor().await?;
        let daa = node.block_daa(head).await?;
        // The bootstrap cursor has no replayed transactions, but a shallow
        // reorg can still return to it as the common block.
        Ok(Self { network: node.network.to_string(), blocks: vec![ChainBlock { hash: head, daa, transactions: vec![] }], head, daa })
    }

    pub async fn open(node: &Node) -> Result<Self> {
        Self::open_with_recent(node, |_| {}).await
    }

    /// Publish the newest offers before fetching accepted transactions for
    /// the older part of the window.
    pub async fn open_with_recent(node: &Node, mut publish: impl FnMut(&Self)) -> Result<Self> {
        let daa = node.info().await?.virtual_daa_score;
        let first_daa = daa.saturating_sub(MAX_OFFER_LIFETIME_DAA + 16);
        let mut anchor = node.matchmaking_recent_cursor(daa.saturating_sub(180)).await?;
        let mut recent = Self::read_recent(node, anchor, first_daa).await?;
        publish(&recent);
        // Surface the default one-minute invitations before the long tail.
        for from in [daa.saturating_sub(616), first_daa] {
            if node.block_daa(anchor).await? < from {
                continue;
            }
            let start = node.matchmaking_recent_cursor(from).await?;
            let older = node.delta_until(start, anchor).await?;
            if !older.removed.is_empty() {
                return Err("accepted chain reorganized across the offer window; retry the scan".into());
            }
            recent.prepend(older.added);
            anchor = start;
            if from > first_daa {
                publish(&recent);
            }
        }
        Ok(recent)
    }

    async fn read_recent(node: &Node, start: Hash, first_daa: u64) -> Result<Self> {
        let mut last_error = None;
        for _ in 0..3 {
            let head = node.recovery_head().await?;
            let daa = node.block_daa(head).await?;
            if daa.saturating_sub(MAX_OFFER_LIFETIME_DAA) < first_daa {
                return Err("chain rolled back beyond the scanned offer window".into());
            }
            if start == head {
                return Ok(Self { network: node.network.to_string(), blocks: vec![], head, daa });
            }
            match node.delta_until(start, head).await {
                Ok(delta) if delta.removed.is_empty() => {
                    return Ok(Self { network: node.network.to_string(), blocks: delta.added, head, daa });
                }
                Ok(_) => return Err("accepted chain reorganized across the recent offer window; retry the scan".into()),
                Err(error) => last_error = Some(error.to_string()),
            }
        }
        Err(last_error.expect("three attempted reads").into())
    }

    fn prepend(&mut self, mut older: Vec<ChainBlock>) {
        older.append(&mut self.blocks);
        self.blocks = older;
    }

    pub async fn update(&mut self, node: &Node) -> Result<()> {
        if node.network.to_string() != self.network {
            return Err("arena cursor belongs to another network".into());
        }
        // The delta supplies both the removals and the replacement blocks
        // from one node snapshot. A separately sampled tip may be gone by now.
        let delta = node.delta(self.head).await?;
        if let Some(common) = delta.common {
            let index = self
                .blocks
                .iter()
                .position(|block| block.hash == common)
                .ok_or("the arena cursor was reorganized; reconstructing the offer window")?;
            self.blocks.truncate(index + 1);
            self.head = common;
            self.daa = self.blocks[index].daa;
        }
        if let Some(head) = delta.added.last() {
            self.head = head.hash;
            self.daa = head.daa;
        }
        self.blocks.extend(delta.added);
        self.blocks.retain(|block| block.daa >= self.daa.saturating_sub(MAX_OFFER_LIFETIME_DAA + 64));
        Ok(())
    }

    pub fn view(&self) -> (Arena, u64) {
        (Arena::from_accepted_chain(&self.network, &self.blocks), self.daa)
    }
}

impl Arena {
    pub async fn discover(node: &Node) -> Result<(Self, u64)> {
        Ok(ArenaWatch::open(node).await?.view())
    }

    pub fn from_accepted_chain(network: &str, blocks: &[ChainBlock]) -> Self {
        let mut arena = Self::default();
        for block in blocks {
            for record in &block.transactions {
                for input in &record.tx.inputs {
                    let prior = input.previous_outpoint;
                    if let Some(claim) = arena.claims.remove(&prior) {
                        arena.spends.insert(prior, record.tx.id());
                        if record.tx.id() == claim.release_outpoint().transaction_id
                            && let Some((host, guest)) = arena.ready_pair(&claim, block.daa)
                        {
                            let deadline = claim.expiry_daa().min(host.issued().min(guest.issued()) + READY_WINDOW_DAA);
                            arena.activations.insert(prior, Activation { claim, deadline });
                        }
                        arena.readiness.retain(|(outpoint, _), _| outpoint != &prior);
                    }
                    if let Some(offer) = arena.offers.remove(&prior) {
                        arena.spends.insert(prior, record.tx.id());
                        if let Ok(claim) = offer.accepted_claim(&record.tx, block.daa) {
                            arena.claims.insert(claim.outpoint(), claim);
                        }
                    }
                }
                if record.tx.payload.starts_with(READY_PREFIX)
                    && let Ok(ready) = Ready::from_payload(network, &record.tx.payload)
                    && let Some(claim) = arena.claims.get(&ready.claim_outpoint())
                    && ready.active(claim, claim.readiness_round(), block.daa)
                {
                    let key = (ready.claim_outpoint(), ready.player());
                    if arena.readiness.get(&key).is_none_or(|prior| prior.issued() < ready.issued()) {
                        arena.readiness.insert(key, ready);
                    }
                }
                if record.tx.payload.starts_with(HEADER)
                    && let Ok(offer) = LiveOffer::from_accepted(network, record, block.daa)
                {
                    arena.offers.insert(offer.cell().outpoint, offer);
                }
            }
        }
        arena
    }

    pub fn offers(&self, current_daa: u64) -> impl Iterator<Item = &LiveOffer> {
        self.offers.values().filter(move |offer| current_daa < offer.cell().state.expiry_daa())
    }

    pub fn ready_for(&self, claim: &AcceptedClaim, player: XOnlyPublicKey, daa: u64) -> bool {
        self.readiness.get(&(claim.outpoint(), player)).is_some_and(|ready| ready.active(claim, claim.readiness_round(), daa))
    }

    fn ready_pair(&self, claim: &AcceptedClaim, daa: u64) -> Option<(&Ready, &Ready)> {
        let host = self.readiness.get(&(claim.outpoint(), claim.host()))?;
        let guest = self.readiness.get(&(claim.outpoint(), claim.guest()))?;
        Ready::both_ready(claim, claim.readiness_round(), host, guest, daa).then_some((host, guest))
    }

    pub fn both_ready(&self, claim: &AcceptedClaim, daa: u64) -> bool {
        self.ready_pair(claim, daa).is_some()
    }

    pub fn prepare_activation(&self, claim: &AcceptedClaim, daa: u64) -> Result<(Activation, Transaction)> {
        let (host, guest) = self.ready_pair(claim, daa).ok_or("both players need fresh readiness signals")?;
        let deadline = claim.expiry_daa().min(host.issued().min(guest.issued()) + READY_WINDOW_DAA);
        let tx = claim.release(host.release_signature, guest.release_signature)?;
        Ok((Activation { claim: claim.clone(), deadline }, tx))
    }

    pub fn activations(&self) -> impl Iterator<Item = &Activation> {
        self.activations.values()
    }

    pub fn spend_of(&self, outpoint: TransactionOutpoint) -> Option<Hash> {
        self.spends.get(&outpoint).copied()
    }

    pub fn claims(&self) -> impl Iterator<Item = &AcceptedClaim> {
        self.claims.values()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adding_older_blocks_keeps_the_recent_head_and_replays_in_order() {
        let block = |daa: u8| ChainBlock { hash: Hash::from_bytes([daa; 32]), daa: u64::from(daa), transactions: vec![] };
        let mut recent = ArenaWatch {
            network: super::super::LEGACY_OFFER_NETWORK.into(),
            blocks: vec![block(3), block(4)],
            head: block(4).hash,
            daa: 4,
        };
        recent.prepend(vec![block(1), block(2)]);
        assert_eq!(recent.blocks.iter().map(|block| block.daa).collect::<Vec<_>>(), [1, 2, 3, 4]);
        assert_eq!(recent.head, block(4).hash);
        assert_eq!(recent.daa, 4);
    }
}
