//! Local single-key wallets. No RPC, key registration or mining is involved.
use super::super::engine::{Funding, Result, pubkey, sign};
use super::{Config, rpc::Node};
use kaspa_addresses::{Address, Prefix, Version};
use kaspa_consensus_core::{
    constants::TX_VERSION_TOCCATA,
    network::{NetworkId, NetworkType},
    tx::{MutableTransaction, Transaction, TransactionOutput},
};
use kaspa_txscript::{pay_to_address_script, script_builder::ScriptBuilder};
use ring::{aead, pbkdf2};
use secp256k1::{Keypair, Secp256k1, SecretKey};
use serde::{Deserialize, Serialize};
use std::{io::Write, num::NonZeroU32, path::Path};
use zeroize::Zeroizing;

/// A standard P2PK input executes one Schnorr signature (100,000 script units).
/// Ten compute-budget units, plus the per-input allowance, cover that execution.
const P2PK_COMPUTE_BUDGET: u16 = 10;

// Intentionally no Debug implementation: this record contains private keys.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredWallet {
    version: u32,
    player_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fee_key: Option<String>,
}

const SEALED_VERSION: u32 = 2;
const WALLET_CONTEXT: &[u8] = b"Kaspa Pong wallet v2";
const WALLET_ROUNDS: NonZeroU32 = NonZeroU32::new(600_000).unwrap();

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EncryptedWallet {
    version: u32,
    salt: [u8; 16],
    nonce: [u8; 12],
    ciphertext: Vec<u8>,
}

#[derive(Debug)]
pub struct PasswordRequired;

impl std::fmt::Display for PasswordRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This wallet is password protected. Open it in an interactive terminal.")
    }
}
impl std::error::Error for PasswordRequired {}

#[derive(Debug)]
pub struct WalletAuthenticationFailed;

impl std::fmt::Display for WalletAuthenticationFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Incorrect password or damaged wallet file")
    }
}
impl std::error::Error for WalletAuthenticationFailed {}

fn encryption_key(password: &str, salt: &[u8]) -> Result<aead::LessSafeKey> {
    let mut key = Zeroizing::new([0u8; 32]);
    pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, WALLET_ROUNDS, salt, password.as_bytes(), &mut *key);
    Ok(aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_256_GCM, &*key).map_err(|_| "invalid wallet encryption key")?))
}

pub struct Wallet {
    pub player: Keypair,
}
impl Drop for Wallet {
    fn drop(&mut self) {
        self.player.non_secure_erase();
    }
}
impl Wallet {
    fn random_key() -> Result<Keypair> {
        loop {
            let mut bytes = [0u8; 32];
            getrandom::getrandom(&mut bytes).map_err(|_| "operating system randomness is unavailable")?;
            if let Ok(secret) = SecretKey::from_slice(&bytes) {
                return Ok(Keypair::from_secret_key(&Secp256k1::new(), &secret));
            }
        }
    }
    pub fn generate() -> Result<Self> {
        Ok(Self { player: Self::random_key()? })
    }

    pub fn load(path: &Path) -> Result<Self> {
        Self::load_with_password(path, None)
    }

    pub fn load_with_password(path: &Path, password: Option<&str>) -> Result<Self> {
        #[derive(Deserialize)]
        struct Header {
            version: u32,
        }
        let contents = Zeroizing::new(std::fs::read(path)?);
        let header: Header = serde_json::from_slice(&contents).map_err(|_| "invalid wallet file")?;
        let mut secret = match header.version {
            1 => {
                let stored: StoredWallet = serde_json::from_slice(&contents).map_err(|_| "invalid wallet file")?;
                let key = Zeroizing::new(stored.player_key);
                key.parse().map_err(|_| "invalid private key in wallet file")?
            }
            SEALED_VERSION => {
                let mut stored: EncryptedWallet = serde_json::from_slice(&contents).map_err(|_| "invalid wallet file")?;
                if stored.ciphertext.len() != 32 + aead::MAX_TAG_LEN {
                    return Err("invalid encrypted wallet length".into());
                }
                let password = password.ok_or(PasswordRequired)?;
                let mut ciphertext = Zeroizing::new(std::mem::take(&mut stored.ciphertext));
                let key = encryption_key(password, &stored.salt)?;
                let plaintext = key
                    .open_in_place(aead::Nonce::assume_unique_for_key(stored.nonce), aead::Aad::from(WALLET_CONTEXT), &mut ciphertext)
                    .map_err(|_| WalletAuthenticationFailed)?;
                SecretKey::from_slice(plaintext).map_err(|_| "invalid private key in wallet file")?
            }
            _ => return Err("unsupported wallet file version".into()),
        };
        let player = Keypair::from_secret_key(&Secp256k1::new(), &secret);
        secret.non_secure_erase();
        Ok(Self { player })
    }

    pub fn save_new(&self, path: &Path) -> Result<()> {
        let stored = StoredWallet { version: 1, player_key: self.player.secret_key().display_secret().to_string(), fee_key: None };
        Self::persist_new(path, &stored)
    }

    pub fn save_new_encrypted(&self, path: &Path, password: &str) -> Result<()> {
        if password.is_empty() {
            return Err("Enter a nonempty wallet password.".into());
        }
        let mut salt = [0; 16];
        let mut nonce = [0; 12];
        getrandom::getrandom(&mut salt).map_err(|_| "operating system randomness is unavailable")?;
        getrandom::getrandom(&mut nonce).map_err(|_| "operating system randomness is unavailable")?;
        let key = encryption_key(password, &salt)?;
        let mut ciphertext = Zeroizing::new(self.player.secret_bytes().to_vec());
        key.seal_in_place_append_tag(aead::Nonce::assume_unique_for_key(nonce), aead::Aad::from(WALLET_CONTEXT), &mut *ciphertext)
            .map_err(|_| "could not encrypt the wallet")?;
        Self::persist_new(path, &EncryptedWallet { version: SEALED_VERSION, salt, nonce, ciphertext: std::mem::take(&mut ciphertext) })
    }

    fn persist_new(path: &Path, stored: &impl Serialize) -> Result<()> {
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;
        // NamedTempFile is created with owner-only permissions on Unix. Persist
        // without replacement so an existing funded key can never be overwritten.
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        temp.write_all(&serde_json::to_vec_pretty(&stored)?)?;
        temp.as_file().sync_all()?;
        temp.persist_noclobber(path).map_err(|e| {
            if e.error.kind() == std::io::ErrorKind::AlreadyExists {
                "wallet already exists; reuse it with --wallet FILE address, or choose a different --out FILE".into()
            } else {
                Box::<dyn std::error::Error>::from(e.error)
            }
        })?;
        Ok(())
    }
}

pub fn public_identity(network: &str, player: &Keypair) -> Result<serde_json::Value> {
    let network: NetworkId = network.parse()?;
    let prefix = match network.network_type {
        NetworkType::Mainnet => Prefix::Mainnet,
        NetworkType::Testnet => Prefix::Testnet,
        NetworkType::Devnet => Prefix::Devnet,
        NetworkType::Simnet => Prefix::Simnet,
    };
    let player_public = player.x_only_public_key().0;
    let address = Address::new(prefix, Version::PubKey, &player_public.serialize()).to_string();
    Ok(serde_json::json!({
        "network": network.to_string(),
        "player": player_public.to_string(),
        "address": address,
        "player_address": address,
    }))
}

/// Spend one mature ordinary wallet UTXO. This intentionally does no game
/// recovery or state transition; it is only for returning ordinary funds.
pub async fn send(node: &Node, config: &Config, key: &Keypair, destination: &str, amount: u64) -> Result<kaspa_consensus_core::Hash> {
    let (transaction, fee) = prepare_send(node, config, key, destination, amount).await?;
    eprintln!("Transaction fee: {} KAS", super::super::menu::format_kas(fee));
    node.submit(&transaction).await
}

pub async fn prepare_send(node: &Node, config: &Config, key: &Keypair, destination: &str, amount: u64) -> Result<(Transaction, u64)> {
    prepare_send_with_fee(node, config, key, destination, amount, SendFee::Estimated(super::fee_policy::policy())).await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendFee {
    Estimated(super::fee_policy::FeePolicy),
    Manual(u64),
}

fn price_send(config: &Config, fee: SendFee, mut build: impl FnMut(u64) -> Result<Transaction>) -> Result<Transaction> {
    match fee {
        SendFee::Manual(0) => Err("transaction fee must be positive".into()),
        SendFee::Manual(value) => build(value),
        SendFee::Estimated(policy) => {
            super::client::priced_transaction_at_rate(config, super::fee_policy::rate_for(config, policy), build)
        }
    }
}

pub async fn prepare_send_with_fee(
    node: &Node,
    config: &Config,
    key: &Keypair,
    destination: &str,
    amount: u64,
    fee: SendFee,
) -> Result<(Transaction, u64)> {
    if amount == 0 {
        return Err("send amount must be positive".into());
    }
    let destination: Address = destination.try_into().map_err(|_| "invalid destination Kaspa address")?;
    if destination.prefix != node.prefix {
        return Err("destination address network differs from the selected node".into());
    }
    let minimum = amount.checked_add(1).ok_or("send amount overflow")?;
    // Send deliberately overrides local game and recovery reservations.
    let coins = node.funding_candidates(&pubkey(key), minimum, config.coinbase_maturity_daa, &[]).await?;
    build_send_with_fee(config, key, &destination, amount, &coins, fee)
}

#[cfg(test)]
fn build_send(config: &Config, key: &Keypair, destination: &Address, amount: u64, coins: &[Funding]) -> Result<(Transaction, u64)> {
    build_send_with_fee(config, key, destination, amount, coins, SendFee::Estimated(super::fee_policy::policy()))
}
fn build_send_with_fee(
    config: &Config,
    key: &Keypair,
    destination: &Address,
    amount: u64,
    coins: &[Funding],
    fee: SendFee,
) -> Result<(Transaction, u64)> {
    let mut last_error = None;
    for funding in coins {
        let build_candidate = |fee| {
            let change = funding
                .utxo
                .amount
                .checked_sub(amount)
                .and_then(|v| v.checked_sub(fee))
                .ok_or("selected coin cannot cover the send amount and fee")?;
            let mut outputs = vec![TransactionOutput::new(amount, pay_to_address_script(destination))];
            if change > 0 {
                outputs.push(TransactionOutput::new(change, funding.utxo.script_public_key.clone()));
            }
            let mut transaction = Transaction::new(
                TX_VERSION_TOCCATA,
                vec![kaspa_consensus_core::tx::TransactionInput::new(funding.outpoint, vec![], 0, 0)],
                outputs,
                0,
                Default::default(),
                0,
                vec![],
            );
            // Ordinary P2PK spends do not execute a covenant, but v1 transactions
            // must still commit enough budget for their signature before pricing.
            transaction.inputs[0].compute_commit = kaspa_consensus_core::mass::ComputeBudget(P2PK_COMPUTE_BUDGET).into();
            let mut mutable = MutableTransaction::new(transaction.clone());
            mutable.entries = vec![Some(funding.utxo.clone())];
            transaction.inputs[0].signature_script = ScriptBuilder::new().add_data(&sign(&mutable, 0, key))?.drain();
            crate::engine::commit_storage_mass(&transaction, vec![funding.utxo.clone()])?;
            crate::engine::transaction_mass(&transaction)?;
            Ok(transaction)
        };
        let transaction = price_send(config, fee, build_candidate).or_else(|error| {
            // Tiny change can exceed the storage limit. For estimated fees only,
            // quote a no-change alternative within the explicit fee cap. The Send
            // review displays its exact fee; manual fees remain exact.
            if let SendFee::Estimated(policy) = fee
                && let Some(remainder) = funding.utxo.amount.checked_sub(amount).filter(|r| *r > 0 && *r <= config.fee_sompi)
                && let Ok(candidate) = build_candidate(remainder)
                && super::client::relay_fee_at_rate(&candidate, config, super::fee_policy::rate_for(config, policy))
                    .is_ok_and(|minimum| remainder >= minimum)
            {
                return Ok(candidate);
            }
            Err(error)
        });
        match transaction {
            Ok(transaction) => {
                let fee = super::client::transaction_fee(&transaction, std::slice::from_ref(&funding.utxo))?;
                return Ok((transaction, fee));
            }
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| "no single mature wallet coin can cover the send amount and fee".into()))
}

pub async fn prepare_send_all(node: &Node, config: &Config, key: &Keypair, destination: &str) -> Result<(Transaction, u64)> {
    prepare_send_all_with_fee(node, config, key, destination, SendFee::Estimated(super::fee_policy::policy())).await
}
pub async fn prepare_send_all_with_fee(
    node: &Node,
    config: &Config,
    key: &Keypair,
    destination: &str,
    fee: SendFee,
) -> Result<(Transaction, u64)> {
    let destination: Address = destination.try_into().map_err(|_| "invalid destination Kaspa address")?;
    if destination.prefix != node.prefix {
        return Err("destination address network differs from the selected node".into());
    }
    // Include reserved coins, as in an ordinary Send. Immature and covenant
    // outputs cannot be spent by this wallet transaction.
    let coins = node.funding_candidates(&pubkey(key), 1, config.coinbase_maturity_daa, &[]).await?;
    let tx = build_send_all_with_fee(config, key, &destination, &coins, fee)?;
    let fee = super::client::transaction_fee(&tx, &coins.iter().map(|coin| coin.utxo.clone()).collect::<Vec<_>>())?;
    Ok((tx, fee))
}

#[cfg(test)]
fn build_send_all(config: &Config, key: &Keypair, destination: &Address, coins: &[Funding]) -> Result<Transaction> {
    build_send_all_with_fee(config, key, destination, coins, SendFee::Estimated(super::fee_policy::policy()))
}
fn build_send_all_with_fee(
    config: &Config,
    key: &Keypair,
    destination: &Address,
    coins: &[Funding],
    fee: SendFee,
) -> Result<Transaction> {
    if coins.is_empty() {
        return Err("no mature wallet coins available to send".into());
    }
    let total = coins.iter().try_fold(0u64, |sum, coin| sum.checked_add(coin.utxo.amount).ok_or("wallet balance overflow"))?;
    price_send(config, fee, |fee| {
        let amount = total.checked_sub(fee).filter(|amount| *amount > 0).ok_or("wallet balance cannot cover the transaction fee")?;
        let inputs = coins
            .iter()
            .map(|coin| {
                let mut input = kaspa_consensus_core::tx::TransactionInput::new(coin.outpoint, vec![], 0, 0);
                input.compute_commit = kaspa_consensus_core::mass::ComputeBudget(P2PK_COMPUTE_BUDGET).into();
                input
            })
            .collect();
        let mut transaction = Transaction::new(
            TX_VERSION_TOCCATA,
            inputs,
            vec![TransactionOutput::new(amount, pay_to_address_script(destination))],
            0,
            Default::default(),
            0,
            vec![],
        );
        let mut mutable = MutableTransaction::new(transaction.clone());
        mutable.entries = coins.iter().map(|coin| Some(coin.utxo.clone())).collect();
        for (index, input) in transaction.inputs.iter_mut().enumerate() {
            input.signature_script = ScriptBuilder::new().add_data(&sign(&mutable, index, key))?.drain();
        }
        crate::engine::commit_storage_mass(&transaction, coins.iter().map(|coin| coin.utxo.clone()).collect())?;
        crate::engine::transaction_mass(&transaction)?;
        Ok(transaction)
    })
}

#[cfg(test)]
mod fee_funding_tests {
    use super::*;
    use crate::engine::p2pk;
    use kaspa_consensus_core::{
        Hash,
        tx::{TransactionOutpoint, UtxoEntry},
    };
    fn coin() -> Funding {
        Funding {
            outpoint: TransactionOutpoint::new(Hash::from_bytes([1; 32]), 0),
            utxo: UtxoEntry::new(100_000_000, p2pk(&[2; 32]), 1, false, None),
        }
    }
    #[test]
    fn manual_send_fee_is_exact_for_amount_and_all_and_rejects_insufficient_funds() {
        let key = Keypair::from_secret_key(&secp256k1::Secp256k1::new(), &secp256k1::SecretKey::from_slice(&[3; 32]).unwrap());
        let destination = Address::new(Prefix::Testnet, Version::PubKey, &pubkey(&key));
        let mut coin = coin();
        coin.utxo.script_public_key = p2pk(&pubkey(&key));
        let config = Config { fee_sompi: 1, ..Default::default() };
        // Explicit approval overrides the automatic cap, never the chosen total.
        for fee in [1, 123_456, 2_000_000] {
            let (tx, actual) =
                build_send_with_fee(&config, &key, &destination, 50_000_000, &[coin.clone()], SendFee::Manual(fee)).unwrap();
            assert_eq!(actual, fee);
            assert_eq!(tx.outputs[0].value, 50_000_000);
            assert_eq!(tx.outputs[1].value, coin.utxo.amount - 50_000_000 - fee);
            argent_runtime::execute_input_with_covenants(&tx, vec![coin.utxo.clone()], 0).unwrap();
            let tx = build_send_all_with_fee(&config, &key, &destination, &[coin.clone()], SendFee::Manual(fee)).unwrap();
            assert_eq!(tx.outputs[0].value, coin.utxo.amount - fee);
            argent_runtime::execute_input_with_covenants(&tx, vec![coin.utxo.clone()], 0).unwrap();
        }
        for fee in [0, coin.utxo.amount, u64::MAX] {
            assert!(build_send_with_fee(&config, &key, &destination, 50_000_000, &[coin.clone()], SendFee::Manual(fee)).is_err());
            assert!(build_send_all_with_fee(&config, &key, &destination, &[coin.clone()], SendFee::Manual(fee)).is_err());
        }
    }
    #[test]
    fn send_selects_coin_using_actual_fee_instead_of_cap() {
        let key = Keypair::from_secret_key(&secp256k1::Secp256k1::new(), &secp256k1::SecretKey::from_slice(&[3; 32]).unwrap());
        let destination = Address::new(Prefix::Testnet, Version::PubKey, &pubkey(&key));
        let config = Config::default();
        let amount = 100_000_000;
        let mut too_small = coin();
        too_small.utxo.script_public_key = p2pk(&pubkey(&key));
        too_small.utxo.amount = amount + 1;
        let mut enough = too_small.clone();
        enough.outpoint = TransactionOutpoint::new(Hash::from_bytes([2; 32]), 0);
        enough.utxo.amount = amount + 1_000_000;
        assert!(build_send(&config, &key, &destination, amount, &[]).is_err());
        assert!(build_send(&config, &key, &destination, amount, &[too_small.clone()]).is_err());
        let (tx, fee) = build_send(&config, &key, &destination, amount, &[too_small, enough.clone()]).unwrap();
        assert_eq!(tx.inputs[0].previous_outpoint, enough.outpoint);
        assert_eq!(tx.outputs[0].value, amount);
        assert_eq!(tx.outputs.len(), 1, "avoid a storage-expensive tiny change output");
        assert!(fee <= 1_000_000 && fee < config.fee_sompi);
        assert_eq!(tx.outputs.iter().map(|output| output.value).sum::<u64>() + fee, enough.utxo.amount);
        use kaspa_consensus_core::hashing::{
            sighash::{SigHashReusedValuesUnsync, calc_schnorr_signature_hash},
            sighash_type::SIG_HASH_ALL,
        };
        let mut signed = MutableTransaction::new(tx.clone());
        signed.entries = vec![Some(enough.utxo)];
        let signature = secp256k1::schnorr::Signature::from_slice(&tx.inputs[0].signature_script[1..65]).unwrap();
        let hash = calc_schnorr_signature_hash(&signed.as_verifiable(), 0, SIG_HASH_ALL, &SigHashReusedValuesUnsync::new());
        secp256k1::Secp256k1::verification_only()
            .verify_schnorr(&signature, &secp256k1::Message::from_digest_slice(&hash.as_bytes()).unwrap(), &key.x_only_public_key().0)
            .unwrap();
    }
    #[test]
    fn send_all_combines_coins_and_deducts_fee() {
        let key = Keypair::from_secret_key(&secp256k1::Secp256k1::new(), &secp256k1::SecretKey::from_slice(&[3; 32]).unwrap());
        let destination = Address::new(Prefix::Testnet, Version::PubKey, &pubkey(&key));
        let mut first = coin();
        first.utxo.script_public_key = p2pk(&pubkey(&key));
        let mut second = first.clone();
        second.outpoint = TransactionOutpoint::new(Hash::from_bytes([2; 32]), 0);
        second.utxo.amount = 200_000_000;
        let coins = [first, second];
        let tx = build_send_all(&Config::default(), &key, &destination, &coins).unwrap();
        assert_eq!(tx.inputs.len(), 2);
        assert_eq!(tx.outputs.len(), 1);
        assert!(tx.outputs[0].value < 300_000_000 && tx.outputs[0].value > 0);
        assert!(tx.inputs.iter().all(|input| !input.signature_script.is_empty()));
        assert_eq!(300_000_000 - tx.outputs[0].value, super::super::client::relay_fee(&tx, &Config::default()).unwrap());
        let mut signed = MutableTransaction::new(tx.clone());
        signed.entries = coins.iter().map(|coin| Some(coin.utxo.clone())).collect();
        for (index, input) in tx.inputs.iter().enumerate() {
            use kaspa_consensus_core::hashing::{
                sighash::{SigHashReusedValuesUnsync, calc_schnorr_signature_hash},
                sighash_type::SIG_HASH_ALL,
            };
            assert_eq!(input.signature_script.len(), 66);
            assert_eq!(input.signature_script[0], 65);
            let hash = calc_schnorr_signature_hash(&signed.as_verifiable(), index, SIG_HASH_ALL, &SigHashReusedValuesUnsync::new());
            let signature = secp256k1::schnorr::Signature::from_slice(&input.signature_script[1..65]).unwrap();
            secp256k1::Secp256k1::verification_only()
                .verify_schnorr(
                    &signature,
                    &secp256k1::Message::from_digest_slice(&hash.as_bytes()).unwrap(),
                    &key.x_only_public_key().0,
                )
                .unwrap();
            assert_eq!(input.signature_script[65], SIG_HASH_ALL.to_u8());
        }
        assert!(build_send_all(&Config::default(), &key, &destination, &[]).is_err());
    }
    #[test]
    fn p2pk_budget_covers_one_signature() {
        use kaspa_consensus_core::{mass::ComputeBudget, tx::ComputeCommit};
        let budget: ComputeCommit = ComputeBudget(P2PK_COMPUTE_BUDGET).into();
        assert!(budget.allowed_script_units().0 >= 100_000);
        let too_small: ComputeCommit = ComputeBudget(P2PK_COMPUTE_BUDGET - 1).into();
        assert!(too_small.allowed_script_units().0 < 100_000);
    }
}
