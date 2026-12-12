use argent_runtime::{EntryCall, TxBuilder, TxContext, args, execute_input_with_covenants, state};
use kaspa_consensus_core::{
    Hash,
    tx::{CovenantBinding, TransactionOutpoint, UtxoEntry},
};
use kaspa_pong::{
    engine::{Funding, accepted_cell, build, p2pk, pubkey, sign},
    reusable::fund,
};
use secp256k1::{Keypair, SECP256K1, SecretKey};

fn key(byte: u8) -> Keypair {
    Keypair::from_secret_key(SECP256K1, &SecretKey::from_slice(&[byte; 32]).unwrap())
}

fn coin(id: u8, owner: &Keypair, amount: u64) -> Funding {
    Funding {
        outpoint: TransactionOutpoint::new(Hash::from_bytes([id; 32]), 0),
        utxo: UtxoEntry::new(amount, p2pk(&pubkey(owner)), 100, false, None),
    }
}

#[test]
fn matchmaking_claim_and_expiry_protect_both_balances() {
    let scratch = tempfile::tempdir().unwrap();
    let artifact = argent::build_file(concat!(env!("CARGO_MANIFEST_DIR"), "/contracts/matchmaking.ag"), scratch.path()).unwrap();
    let installed: argent_runtime::Artifact = serde_json::from_str(include_str!("../../artifacts/matchmaking/artifact.json")).unwrap();
    assert_eq!(artifact.id, installed.id);
    let b = TxBuilder::new(&artifact).unwrap();
    let host = key(1);
    let guest = key(2);
    let other = key(3);
    let tag = vec![42; 8];
    let wager = 500_000_000;
    let marker = 100_000_000;
    let fee = 50_000;
    let offer_state = state! { host: pubkey(&host), tag: tag.clone(), wager: wager as i64, expiry: 1_000_i64 };

    let host_coin = coin(1, &host, 2 * wager);
    let ctx = TxContext::new().actor_genesis_output(0, "launch::offer", "PublicOffer", offer_state.clone(), marker);
    let tx = build(&b, &fund(ctx, &[host_coin.clone()], &host, marker + fee).unwrap()).unwrap();
    execute_input_with_covenants(&tx, vec![host_coin.utxo], 0).unwrap();
    assert_eq!(tx.outputs[0].value, marker);
    assert_eq!(tx.outputs[1].value, 2 * wager - marker - fee);
    let offer = accepted_cell(&tx, 0, 150, offer_state);

    let claim = |guest: Keypair, marker_payout| {
        let funding = coin(guest.secret_bytes()[0], &guest, 2 * wager);
        let guest_key = pubkey(&guest);
        let claim_state = state! { host: pubkey(&host), guest: guest_key.clone(), tag: tag.clone(),
        wager: wager as i64, expiry: 1_000_i64 };
        let args = EntryCall::new("claim").args_with(move |tx, i| args![guest_key.clone(), sign(tx, i, &guest)]);
        let ctx = TxContext::new()
            .actor_input("PublicOffer", offer.state.clone(), args, offer.outpoint, offer.utxo.clone(), 0)
            .actor_output("PublicClaim", claim_state.clone(), CovenantBinding::new(0, offer.utxo.covenant_id.unwrap()), wager)
            .output(p2pk(&pubkey(&host)), None, marker_payout);
        let tx = build(&b, &fund(ctx, &[funding.clone()], &guest, wager + fee).unwrap());
        (tx, vec![offer.utxo.clone(), funding.utxo], claim_state)
    };
    let (tx, entries, claim_state) = claim(guest, marker);
    let tx = tx.expect("valid claim");
    for index in 0..2 {
        execute_input_with_covenants(&tx, entries.clone(), index).unwrap();
    }
    let (other_tx, other_entries, _) = claim(other, marker);
    let other_tx = other_tx.expect("competing claim");
    execute_input_with_covenants(&other_tx, other_entries, 0).unwrap();
    assert_eq!(tx.inputs[0].previous_outpoint, other_tx.inputs[0].previous_outpoint);
    assert_ne!(tx.id(), other_tx.id());
    assert!(claim(guest, marker - 1).0.is_err());

    let claim = accepted_cell(&tx, 0, 250, claim_state);
    let refund = |signer: Keypair, delay| {
        let args = EntryCall::new("refund").args_with(move |tx, i| args![sign(tx, i, &signer), fee as i64]);
        let ctx = TxContext::new()
            .actor_input("PublicClaim", claim.state.clone(), args, claim.outpoint, claim.utxo.clone(), delay)
            .output(p2pk(&pubkey(&guest)), None, wager - fee);
        build(&b, &ctx)
    };
    assert!(refund(guest, 749).is_err());
    assert!(refund(other, 750).is_err());
    execute_input_with_covenants(&refund(guest, 750).unwrap(), vec![claim.utxo.clone()], 0).unwrap();

    let commit = |guest_signature: Keypair| {
        let args = EntryCall::new("commit").args_with(move |tx, i| args![sign(tx, i, &host), sign(tx, i, &guest_signature)]);
        let ctx = TxContext::new()
            .actor_input("PublicClaim", claim.state.clone(), args, claim.outpoint, claim.utxo.clone(), 0)
            .output(p2pk(&pubkey(&guest)), None, wager - fee);
        build(&b, &ctx)
    };
    assert!(commit(other).is_err());
    execute_input_with_covenants(&commit(guest).unwrap(), vec![claim.utxo], 0).unwrap();
}
