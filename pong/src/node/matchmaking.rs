//! Signed announcements for network-scoped public Pong offers.
//!
//! An announcement proves authorship and terms. The chain reader must also
//! verify the offer output before treating an announcement as claimable.
use super::invitations::{GameTerms, RENDEZVOUS_BYTES, new_rendezvous_tag, rendezvous_code};
use crate::engine::{GameSpeed, Result, default_win_score};
use secp256k1::{Keypair, Message, SECP256K1, XOnlyPublicKey, schnorr::Signature};

mod arena;
mod readiness;
mod receipts;
mod transactions;
pub use arena::{Activation, Arena, ArenaWatch};
pub use readiness::{READY_WINDOW_DAA, Ready};
pub use receipts::{Receipt, Refundable};
pub use transactions::{AcceptedClaim, LiveOffer, RELEASE_FEE, runtime};

// Preserve the signature domain and receipt path of previously posted offers.
const LEGACY_OFFER_NETWORK: &str = "testnet-10";

fn canonical_network(network: &str) -> Result<String> {
    Ok(network.parse::<kaspa_consensus_core::network::NetworkId>()?.to_string())
}

pub fn min_release_fee(tx: &kaspa_consensus_core::tx::Transaction, config: &super::Config) -> Result<u64> {
    super::client::relay_fee_at_rate(tx, config, config.relay_fee_per_kg)
}

// Public offers have their own version and game identifier. The embedded
// rendezvous tag uses the same terms encoding as the released private codes.
const HEADER: &[u8; 7] = b"KASL\x01\x01\x0a";
const SIGNED_LEN: usize = HEADER.len() + 32 + RENDEZVOUS_BYTES + 8;
const SIGNATURE_LEN: usize = 64;
pub const MAX_OFFER_LIFETIME_DAA: u64 = 6_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicOffer {
    network: String,
    host: XOnlyPublicKey,
    tag: [u8; RENDEZVOUS_BYTES],
    expiry_daa: u64,
    signature: Signature,
}

impl PublicOffer {
    pub fn create(network: &str, host: &Keypair, terms: GameTerms, acceptance_anchor_daa: u64, lifetime_daa: u64) -> Result<Self> {
        let network = canonical_network(network)?;
        let expiry_daa = acceptance_anchor_daa.checked_add(lifetime_daa).ok_or("offer expiry overflow")?;
        Self::check_lifetime(acceptance_anchor_daa, expiry_daa)?;
        let public = host.x_only_public_key().0;
        let tag = new_rendezvous_tag(terms)?;
        let signed = Self::signed_bytes(public, tag, expiry_daa);
        let signature = host.sign_schnorr(Self::message(&network, &signed));
        Ok(Self { network, host: public, tag, expiry_daa, signature })
    }

    pub fn from_payload(network: &str, payload: &[u8], accepted_daa: u64) -> Result<Self> {
        let offer = Self::decode(network, payload)?;
        Self::check_lifetime(accepted_daa, offer.expiry_daa)?;
        Ok(offer)
    }

    fn decode(network: &str, payload: &[u8]) -> Result<Self> {
        let network = canonical_network(network)?;
        if payload.len() != SIGNED_LEN + SIGNATURE_LEN || !payload.starts_with(HEADER) {
            return Err("invalid public Pong offer payload".into());
        }
        let (signed, signature) = payload.split_at(SIGNED_LEN);
        let fields = &signed[HEADER.len()..];
        let host = XOnlyPublicKey::from_slice(&fields[..32])?;
        let tag = fields[32..32 + RENDEZVOUS_BYTES].try_into()?;
        let expiry_daa = u64::from_le_bytes(fields[32 + RENDEZVOUS_BYTES..].try_into()?);
        GameTerms::from_tag(&tag)?;
        let signature = Signature::from_slice(signature)?;
        SECP256K1.verify_schnorr(&signature, &Self::message(&network, signed), &host)?;
        Ok(Self { network, host, tag, expiry_daa, signature })
    }

    pub fn payload(&self) -> Vec<u8> {
        let mut payload = Self::signed_bytes(self.host, self.tag, self.expiry_daa);
        payload.extend(self.signature.as_ref());
        payload
    }

    pub fn host(&self) -> XOnlyPublicKey {
        self.host
    }

    pub fn terms(&self) -> Result<GameTerms> {
        GameTerms::from_tag(&self.tag)
    }

    pub fn game_code(&self) -> Result<String> {
        rendezvous_code(&self.host.serialize(), &self.tag)
    }

    pub fn expiry_daa(&self) -> u64 {
        self.expiry_daa
    }

    pub fn is_standard(&self) -> Result<bool> {
        let terms = self.terms()?;
        Ok(!matches!(terms.speed, GameSpeed::Manual(_))
            && i64::from(terms.win_score) == default_win_score(i64::from(terms.ball_count)))
    }

    fn signed_bytes(host: XOnlyPublicKey, tag: [u8; RENDEZVOUS_BYTES], expiry_daa: u64) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(SIGNED_LEN);
        bytes.extend(HEADER);
        bytes.extend(host.serialize());
        bytes.extend(tag);
        bytes.extend(expiry_daa.to_le_bytes());
        bytes
    }

    fn check_lifetime(anchor: u64, expiry: u64) -> Result<()> {
        if expiry <= anchor || expiry - anchor > MAX_OFFER_LIFETIME_DAA {
            return Err("public offer expiry is outside the supported window".into());
        }
        Ok(())
    }

    fn message(network: &str, signed: &[u8]) -> Message {
        let mut hash = blake2b_simd::Params::new().hash_length(32).to_state();
        hash.update(b"KaspaPong/public-offer/v1\0");
        if network != LEGACY_OFFER_NETWORK {
            hash.update(b"network\0").update(network.as_bytes()).update(b"\0");
        }
        let digest = hash.update(signed).finalize();
        Message::from_digest(digest.as_bytes().try_into().unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::invitations::parse_rendezvous_code;
    use secp256k1::SecretKey;

    fn host() -> Keypair {
        Keypair::from_secret_key(SECP256K1, &SecretKey::from_slice(&[3; 32]).unwrap())
    }

    fn terms() -> GameTerms {
        GameTerms { speed: GameSpeed::Fast, ball_count: 3, win_score: 6, stake_kas: 5 }
    }

    #[test]
    fn signed_offer_discloses_release_compatible_terms() {
        let host = host();
        let offer = PublicOffer::create(LEGACY_OFFER_NETWORK, &host, terms(), 1_000, 2_000).unwrap();
        let recovered = PublicOffer::from_payload(LEGACY_OFFER_NETWORK, &offer.payload(), 1_025).unwrap();
        assert_eq!(recovered, offer);
        assert_eq!(recovered.expiry_daa(), 3_000);
        assert_eq!(recovered.host(), host.x_only_public_key().0);
        let (owner, _, disclosed) = parse_rendezvous_code(&recovered.game_code().unwrap()).unwrap();
        assert_eq!(owner, host.x_only_public_key().0.serialize());
        assert_eq!(disclosed, terms());
        assert!(recovered.is_standard().unwrap());
        let custom =
            PublicOffer::create(LEGACY_OFFER_NETWORK, &host, GameTerms { speed: GameSpeed::Manual(9), ..terms() }, 1_000, 2_000)
                .unwrap();
        assert!(!custom.is_standard().unwrap());
    }

    #[test]
    fn rejects_changed_terms_cross_network_and_expired_announcements() {
        let offer = PublicOffer::create(LEGACY_OFFER_NETWORK, &host(), terms(), 1_000, 2_000).unwrap();
        let mut payload = offer.payload();
        assert!(PublicOffer::from_payload("mainnet", &payload, 1_000).is_err());
        assert!(PublicOffer::from_payload(LEGACY_OFFER_NETWORK, &payload, 3_000).is_err());
        payload[HEADER.len() + 32 + RENDEZVOUS_BYTES - 1] ^= 1;
        assert!(PublicOffer::from_payload(LEGACY_OFFER_NETWORK, &payload, 1_000).is_err());
        assert!(PublicOffer::create(LEGACY_OFFER_NETWORK, &host(), terms(), 1_000, MAX_OFFER_LIFETIME_DAA + 1).is_err());
    }

    #[test]
    fn accepted_chain_records_recover_an_offline_hosts_offer_and_guests_claim() {
        for network in [LEGACY_OFFER_NETWORK, "mainnet"] {
            check_public_match(network);
        }
    }

    fn check_public_match(network: &str) {
        use crate::{
            engine::{Funding, p2pk, pubkey},
            node::tracker::{AcceptedTx, ChainBlock},
        };
        use kaspa_consensus_core::{
            Hash,
            tx::{TransactionOutpoint, UtxoEntry},
        };

        let host = host();
        let guest = Keypair::from_secret_key(SECP256K1, &SecretKey::from_slice(&[4; 32]).unwrap());
        let fund = |owner: &Keypair, id| Funding {
            outpoint: TransactionOutpoint::new(Hash::from_bytes([id; 32]), 0),
            utxo: UtxoEntry::new(1_000_000_000, p2pk(&pubkey(owner)), 100, false, None),
        };
        let host_coin = fund(&host, 1);
        let guest_coin = fund(&guest, 2);
        let fee = 50_000;
        let marker = 100_000_000;
        let offer = PublicOffer::create(network, &host, terms(), 1_000, 1_000).unwrap();
        let published = offer.publish(&host, marker, std::slice::from_ref(&host_coin), fee).unwrap();
        assert_eq!(published.outputs[0].value, marker);
        let temp = tempfile::tempdir().unwrap();
        let receipt = Receipt::publication(published.clone(), &offer);
        receipt.save(temp.path(), &host).unwrap();
        receipt.save(temp.path(), &host).unwrap();
        assert_eq!(Receipt::load(network, temp.path(), &host).unwrap()[0].transaction().id(), published.id());
        assert!(Receipt::load(network, temp.path(), &guest).unwrap().is_empty());
        let other_network = if network == "mainnet" { LEGACY_OFFER_NETWORK } else { "mainnet" };
        assert!(Receipt::load(other_network, temp.path(), &host).unwrap().is_empty());
        assert!(PublicOffer::from_payload(other_network, &offer.payload(), 1_001).is_err());
        if network == LEGACY_OFFER_NETWORK {
            let mut legacy = serde_json::to_value(Receipt::publication(published.clone(), &offer)).unwrap();
            legacy.as_object_mut().unwrap().remove("network");
            let legacy: Receipt = serde_json::from_value(legacy).unwrap();
            assert_eq!(legacy.offer().unwrap(), offer);
        }

        let mut accepted = AcceptedTx { tx: published, inputs: vec![host_coin.utxo.clone()] };

        accepted.inputs[0] = guest_coin.utxo.clone();
        assert!(LiveOffer::from_accepted(network, &accepted, 1_001).is_err());
        accepted.inputs[0] = host_coin.utxo;
        let recovered = LiveOffer::from_accepted(network, &accepted, 1_001).unwrap();
        let claim = recovered.claim(&guest, 1_010, &[guest_coin], fee).unwrap();
        assert_eq!(claim.outputs[1].value, marker);
        assert_eq!(claim.outputs[1].script_public_key, p2pk(&pubkey(&host)));
        let opened = ChainBlock { hash: Hash::from_bytes([7; 32]), daa: 1_001, transactions: vec![accepted] };
        let reserved = ChainBlock {
            hash: Hash::from_bytes([8; 32]),
            daa: 1_012,
            transactions: vec![AcceptedTx { tx: claim.clone(), inputs: vec![] }],
        };
        assert_eq!(Arena::from_accepted_chain(other_network, &[opened.clone(), reserved.clone()]).claims().count(), 0);
        let arena = Arena::from_accepted_chain(network, &[opened.clone(), reserved.clone()]);
        assert_eq!(arena.offers(1_012).count(), 0);
        assert_eq!(arena.claims().count(), 1);
        let reorganized = Arena::from_accepted_chain(network, std::slice::from_ref(&opened));
        assert_eq!(reorganized.offers(1_012).count(), 1);
        assert_eq!(reorganized.offers(2_000).count(), 0);
        assert_eq!(reorganized.claims().count(), 0);

        Receipt::claim(claim.clone(), &offer, guest.x_only_public_key().0).save(temp.path(), &guest).unwrap();
        assert_eq!(Receipt::load(network, temp.path(), &guest).unwrap()[0].transaction().id(), claim.id());
        let recovered_claim = recovered.accepted_claim(&claim, 1_012).unwrap();
        let round = recovered_claim.readiness_round();
        let ready_transaction = |key: &Keypair, id, daa| {
            let signed = Ready::sign(&recovered_claim, round, key, daa).unwrap();
            let mut invalid_payload = signed.payload();
            let end = invalid_payload.len() - 1;
            invalid_payload[end] ^= 1;
            assert!(Ready::from_payload(network, &invalid_payload).is_err());
            let coin = fund(key, id);
            let tx = signed.publish(key, std::slice::from_ref(&coin), fee).unwrap();
            let config = crate::node::Config::default();
            let relay_fee = crate::node::client::relay_fee_at_rate(&tx, &config, config.relay_fee_per_kg).unwrap();
            println!("Single-input Ready relay fee at the default rate: {relay_fee} sompi");
            AcceptedTx { tx, inputs: vec![coin.utxo] }
        };
        let host_signal =
            ChainBlock { hash: Hash::from_bytes([11; 32]), daa: 1_101, transactions: vec![ready_transaction(&host, 5, 1_100)] };
        let guest_signal =
            ChainBlock { hash: Hash::from_bytes([12; 32]), daa: 1_121, transactions: vec![ready_transaction(&guest, 6, 1_120)] };
        let mut chain = vec![opened, reserved, host_signal];
        let waiting = Arena::from_accepted_chain(network, &chain);
        assert!(waiting.ready_for(&recovered_claim, host.x_only_public_key().0, 1_110));
        assert!(!waiting.both_ready(&recovered_claim, 1_110));
        chain.push(guest_signal);
        let paired = Arena::from_accepted_chain(network, &chain);
        assert!(paired.both_ready(&recovered_claim, 1_130));
        assert!(!paired.both_ready(&recovered_claim, 1_100 + READY_WINDOW_DAA));

        let (_, release) = paired.prepare_activation(&recovered_claim, 1_130).unwrap();
        assert_eq!(release.outputs[0].value, 500_000_000 - RELEASE_FEE);
        assert_eq!(release.id(), recovered_claim.release_outpoint().transaction_id);
        assert!(min_release_fee(&release, &crate::node::Config::default()).unwrap() <= RELEASE_FEE);
        assert!(waiting.prepare_activation(&recovered_claim, 1_110).is_err());
        assert!(paired.prepare_activation(&recovered_claim, 1_400).is_err());
        let release_block = |daa| ChainBlock {
            hash: Hash::from_bytes([14; 32]),
            daa,
            transactions: vec![AcceptedTx { tx: release.clone(), inputs: vec![] }],
        };
        assert_eq!(paired.activations().count(), 0);
        chain.push(release_block(1_400));
        assert_eq!(Arena::from_accepted_chain(network, &chain).activations().count(), 0);
        chain.pop();
        chain.push(release_block(1_131));
        let active = Arena::from_accepted_chain(network, &chain);
        assert_eq!(active.activations().next().unwrap().deadline, 1_400);
        assert_eq!(active.claims().count(), 0);

        let proposal = Hash::from_bytes([9; 32]);
        let host_ready = Ready::sign(&recovered_claim, proposal, &host, 1_100).unwrap();
        let guest_ready = Ready::sign(&recovered_claim, proposal, &guest, 1_120).unwrap();
        assert!(!Ready::both_ready(&recovered_claim, proposal, &host_ready, &host_ready, 1_130));
        assert!(!Ready::both_ready(&recovered_claim, proposal, &host_ready, &guest_ready, 1_105));
        assert!(Ready::both_ready(&recovered_claim, proposal, &host_ready, &guest_ready, 1_130));
        assert!(!Ready::both_ready(&recovered_claim, proposal, &host_ready, &guest_ready, 1_100 + READY_WINDOW_DAA));
        assert!(!Ready::both_ready(&recovered_claim, Hash::from_bytes([10; 32]), &host_ready, &guest_ready, 1_130));
        assert!(Ready::sign(&recovered_claim, proposal, &host, 2_000).is_err());

        assert!(recovered_claim.refund(&guest, 1_999, fee).is_err());
        let refund = recovered_claim.refund(&guest, 2_000, fee).unwrap();
        assert_eq!(refund.inputs[0].sequence, 988);
        assert_eq!(refund.outputs[0].value, 500_000_000 - fee);
        assert_eq!(refund.outputs[0].script_public_key, p2pk(&pubkey(&guest)));
        assert!(recovered_claim.refund(&host, 2_000, fee).is_err());

        let saved_guest = Receipt::load(network, temp.path(), &guest).unwrap().pop().unwrap();
        assert!(saved_guest.submitted_recovery(temp.path(), &guest).unwrap().is_none());
        saved_guest.record_recovery(temp.path(), &guest, &refund).unwrap();
        let after_restart = Receipt::load(network, temp.path(), &guest).unwrap();
        assert_eq!(after_restart.len(), 1);
        assert_eq!(after_restart[0].submitted_recovery(temp.path(), &guest).unwrap().unwrap().id(), refund.id());

        let withdrawal = recovered.withdraw(&host, fee).unwrap();
        assert_eq!(withdrawal.outputs[0].value, marker - fee);
        assert_eq!(withdrawal.outputs[0].script_public_key, p2pk(&pubkey(&host)));
    }
}
