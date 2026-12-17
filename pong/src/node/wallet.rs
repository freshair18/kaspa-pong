//! Local Kaspa wallet storage and transaction signing.
use super::super::engine::{Funding, Result, p2pk, pubkey, sign};
use super::{Config, rpc::Node};
use borsh::BorshDeserialize;
use kaspa_addresses::{Address, Prefix, Version};
use kaspa_bip32::{ChildNumber, ExtendedPrivateKey, ExtendedPublicKey, Language, Mnemonic, WordCount};
use kaspa_consensus_core::{
    constants::TX_VERSION_TOCCATA,
    network::{NetworkId, NetworkType},
    tx::{MutableTransaction, ScriptPublicKey, Transaction, TransactionInput, TransactionOutpoint, TransactionOutput},
};
use kaspa_txscript::{pay_to_address_script, script_builder::ScriptBuilder};
use kaspa_wallet_core::{
    account::{Account, bip32},
    prelude::{EncryptionKind, Secret, Wallet as KaspaWallet},
    storage::{
        PrvKeyData,
        local::{Payload, WalletStorage},
    },
};
use secp256k1::{Keypair, Secp256k1, SecretKey};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    io::Write,
    path::Path,
    sync::Arc,
};
use unicode_normalization::UnicodeNormalization;

/// Launchers run in the game directory. Also support invoking a binary from the workspace root.
pub fn shared_dir(game: &Path) -> std::path::PathBuf {
    if game.join("pong/Cargo.toml").is_file() || game.join("brick-race/Cargo.toml").is_file() {
        game.join("wallets")
    } else {
        game.join("../wallets")
    }
}
use zeroize::Zeroizing;

/// A standard P2PK input executes one Schnorr signature (100,000 script units).
/// Ten compute-budget units, plus the per-input allowance, cover that execution.
const P2PK_COMPUTE_BUDGET: u16 = 10;

// Intentionally no Debug implementation: this record contains private keys.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredWallet {
    #[serde(rename = "version")]
    _version: u32,
    player_key: String,
    #[serde(default, rename = "fee_key")]
    _fee_key: Option<serde::de::IgnoredAny>,
}

type AccountXpub = ExtendedPublicKey<kaspa_bip32::secp256k1::PublicKey>;

const ACCOUNT_INDEX: u64 = 0;
pub const ADDRESS_DISCOVERY_EXTENT: u32 = 128;
const ENCRYPTION: EncryptionKind = EncryptionKind::XChaCha20Poly1305;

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

#[derive(Debug)]
pub struct Bip39PassphraseRequired;

impl std::fmt::Display for Bip39PassphraseRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This wallet requires its BIP39 passphrase.")
    }
}
impl std::error::Error for Bip39PassphraseRequired {}

#[derive(Debug)]
pub struct Bip39AuthenticationFailed;

impl std::fmt::Display for Bip39AuthenticationFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Incorrect BIP39 passphrase or damaged wallet key")
    }
}
impl std::error::Error for Bip39AuthenticationFailed {}

fn normalize_bip39_passphrase(passphrase: &str) -> Secret {
    let normalized = Zeroizing::new(passphrase.nfkd().collect::<String>());
    Secret::from(normalized.as_bytes())
}

pub struct Wallet {
    pub player: Keypair,
    mnemonic: Option<Mnemonic>,
    bip39_passphrase: Option<Secret>,
    account_xpub: Option<AccountXpub>,
}
impl Drop for Wallet {
    fn drop(&mut self) {
        self.player.non_secure_erase();
    }
}
impl Wallet {
    pub fn generate() -> Result<Self> {
        Self::from_mnemonic(Mnemonic::random(WordCount::Words24, Language::English)?, None)
    }

    pub fn parse_recovery_phrase(phrase: &str) -> Result<Mnemonic> {
        let words = phrase.split_whitespace().collect::<Vec<_>>();
        if words.len() != 24 {
            return Err(format!("Expected 24 recovery words. Found {}.", words.len()).into());
        }
        let mut normalized = Zeroizing::new(String::new());
        let wordlist = Language::English.wordlist();
        for (index, word) in words.iter().enumerate() {
            let word = Zeroizing::new(word.to_ascii_lowercase());
            if !wordlist.iter().any(|entry| entry == word.as_str()) {
                return Err(format!("Word {} is outside the English BIP39 list.", index + 1).into());
            }
            if index > 0 {
                normalized.push(' ');
            }
            normalized.push_str(&word);
        }
        Mnemonic::new(normalized.as_str(), Language::English)
            .map_err(|_| "Recovery phrase checksum failed. Check the words and their order.".into())
    }

    pub fn import_mnemonic(mnemonic: Mnemonic, passphrase: &str) -> Result<Self> {
        let passphrase = (!passphrase.is_empty()).then(|| normalize_bip39_passphrase(passphrase));
        Self::from_mnemonic(mnemonic, passphrase)
    }

    fn from_mnemonic(mnemonic: Mnemonic, bip39_passphrase: Option<Secret>) -> Result<Self> {
        // The game always uses account zero, receive address zero. This keeps
        // its on-chain player identity stable across sessions.
        let key = account_private_key(&mnemonic, bip39_passphrase.as_ref())?;
        let account_xpub = key.public_key();
        let first = ChildNumber::new(0, false)?;
        let player = derived_keypair(&key.derive_child(first)?.derive_child(first)?)?;
        Ok(Self { player, mnemonic: Some(mnemonic), bip39_passphrase, account_xpub: Some(account_xpub) })
    }

    pub fn account_xpub(&self) -> Option<&AccountXpub> {
        self.account_xpub.as_ref()
    }

    pub fn recovery_phrase(&self) -> Option<&str> {
        self.mnemonic.as_ref().map(Mnemonic::phrase)
    }

    pub fn bip39_passphrase(&self) -> Option<&str> {
        self.bip39_passphrase.as_ref().and_then(|secret| secret.as_str().ok())
    }

    pub fn load(path: &Path) -> Result<Self> {
        Self::load_with_password(path, None)
    }

    pub fn load_with_password(path: &Path, password: Option<&str>) -> Result<Self> {
        Self::load_with_secrets(path, password, None)
    }

    pub fn load_with_secrets(path: &Path, password: Option<&str>, passphrase: Option<&str>) -> Result<Self> {
        #[derive(Deserialize)]
        struct Header {
            version: u32,
        }
        let contents = Zeroizing::new(std::fs::read(path)?);
        if contents.starts_with(&WalletStorage::STORAGE_MAGIC.to_le_bytes()) {
            return Self::load_standard(&contents, password, passphrase);
        }
        let header: Header = serde_json::from_slice(&contents).map_err(|_| "invalid wallet file")?;
        match header.version {
            1 => {}
            2 => {
                return Err(
                    "This wallet uses the discontinued Pong encryption format. Open it with the earlier Pong build to move its funds."
                        .into(),
                );
            }
            _ => return Err("unsupported wallet file version".into()),
        }
        let stored: StoredWallet = serde_json::from_slice(&contents).map_err(|_| "invalid wallet file")?;
        let key = Zeroizing::new(stored.player_key);
        let mut secret: SecretKey = key.parse().map_err(|_| "invalid private key in wallet file")?;
        let player = Keypair::from_secret_key(&Secp256k1::new(), &secret);
        secret.non_secure_erase();
        Ok(Self { player, mnemonic: None, bip39_passphrase: None, account_xpub: None })
    }

    fn load_standard(contents: &[u8], password: Option<&str>, passphrase: Option<&str>) -> Result<Self> {
        let storage = WalletStorage::try_from_slice(contents).map_err(|_| "invalid Kaspa wallet file")?;
        let secret = Secret::from(password.unwrap_or_default());
        let payload = storage.payload(&secret).map_err(|error| match error {
            kaspa_wallet_core::error::Error::WalletDecrypt(_) if password.is_none() => {
                Box::new(PasswordRequired) as Box<dyn std::error::Error>
            }
            kaspa_wallet_core::error::Error::WalletDecrypt(_) => Box::new(WalletAuthenticationFailed),
            _ => "invalid Kaspa wallet payload".into(),
        })?;
        let payload = payload.as_ref();
        let [account] = payload.accounts.as_slice() else { return Err("Pong requires one Kaspa account".into()) };
        let [key] = payload.prv_key_data.as_slice() else { return Err("Pong requires one Kaspa wallet key".into()) };
        if account.kind != bip32::BIP32_ACCOUNT_KIND {
            return Err("Pong requires a standard Kaspa BIP32 account".into());
        }
        let account_data = bip32::Payload::try_load(account).map_err(|_| "invalid Kaspa account data")?;
        if account_data.account_index != ACCOUNT_INDEX || account_data.ecdsa {
            return Err("Pong requires Kaspa Schnorr account zero".into());
        }
        let mut bip39_passphrase =
            if key.payload.is_encrypted() { Some(Secret::from(passphrase.ok_or(Bip39PassphraseRequired)?.as_bytes())) } else { None };
        let mut mnemonic = key.as_mnemonic(bip39_passphrase.as_ref());
        if matches!(mnemonic, Err(kaspa_wallet_core::error::Error::Chacha20poly1305(_)))
            && let Some(passphrase) = passphrase
        {
            // Open SDK wallets with their exact passphrase first. BIP39 imports
            // use NFKD, so also accept an equivalent spelling at unlock.
            let normalized = normalize_bip39_passphrase(passphrase);
            if normalized.as_ref() != passphrase.as_bytes() {
                mnemonic = key.as_mnemonic(Some(&normalized));
                bip39_passphrase = Some(normalized);
            }
        }
        let mnemonic = mnemonic
            .map_err(|error| match error {
                kaspa_wallet_core::error::Error::Chacha20poly1305(_) => {
                    Box::new(Bip39AuthenticationFailed) as Box<dyn std::error::Error>
                }
                _ => "invalid recovery data in Kaspa wallet".into(),
            })?
            .ok_or("no recovery phrase in this Kaspa wallet")?;
        let expected =
            futures::executor::block_on(key.create_xpub(bip39_passphrase.as_ref(), bip32::BIP32_ACCOUNT_KIND.into(), ACCOUNT_INDEX))?;
        let associated_key = kaspa_wallet_core::prelude::PrvKeyDataId::try_from(account.prv_key_data_ids.clone())?;
        if associated_key != key.id || account_data.xpub_keys.as_ref() != &[expected] {
            return Err("Kaspa account does not match its signing key".into());
        }
        Self::from_mnemonic(mnemonic, bip39_passphrase)
    }

    pub fn save_new(&self, path: &Path) -> Result<()> {
        self.save_standard(path, "")
    }

    pub fn save_new_encrypted(&self, path: &Path, password: &str) -> Result<()> {
        if password.trim().is_empty() {
            return Err("Enter a nonempty wallet password.".into());
        }
        self.save_standard(path, password)
    }

    fn save_standard(&self, path: &Path, password: &str) -> Result<()> {
        let mnemonic = self.mnemonic.as_ref().ok_or("legacy wallets do not have a recovery phrase")?;
        let key = PrvKeyData::try_new_from_mnemonic(mnemonic.clone(), self.bip39_passphrase.as_ref(), ENCRYPTION)?;
        let (account, metadata) = futures::executor::block_on(async {
            let wallet =
                Arc::new(KaspaWallet::try_with_rpc(None, KaspaWallet::resident_store()?, Some(NetworkId::new(NetworkType::Mainnet)))?);
            let xpub = key.create_xpub(self.bip39_passphrase.as_ref(), bip32::BIP32_ACCOUNT_KIND.into(), ACCOUNT_INDEX).await?;
            let account = bip32::Bip32::try_new(&wallet, None, key.id, ACCOUNT_INDEX, Arc::new(vec![xpub]), false).await?;
            Ok::<_, kaspa_wallet_core::error::Error>((account.to_storage()?, account.metadata()?.into_iter().collect()))
        })?;
        let storage = WalletStorage::try_new(
            None,
            None,
            &Secret::from(password),
            ENCRYPTION,
            Payload::new(vec![key], vec![account], vec![]),
            metadata,
        )?;
        Self::persist_new(path, &borsh::to_vec(&storage)?)
    }

    fn persist_new(path: &Path, bytes: &[u8]) -> Result<()> {
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;
        // NamedTempFile is created with owner-only permissions on Unix. Persist
        // without replacement so an existing funded key can never be overwritten.
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        temp.write_all(bytes)?;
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

/// Scan the standard BIP44 receive and change chains using only the account public key.
type AccountPrivateKey = ExtendedPrivateKey<kaspa_bip32::SecretKey>;

fn account_private_key(mnemonic: &Mnemonic, passphrase: Option<&Secret>) -> Result<AccountPrivateKey> {
    let passphrase = passphrase.map(Secret::as_str).transpose()?.unwrap_or_default();
    let mut key = AccountPrivateKey::new(mnemonic.to_seed(passphrase))?;
    for index in [44, 111111, ACCOUNT_INDEX as u32] {
        key = key.derive_child(ChildNumber::new(index, true)?)?;
    }
    Ok(key)
}

fn derived_keypair(key: &AccountPrivateKey) -> Result<Keypair> {
    let bytes = Zeroizing::new(key.private_key().secret_bytes());
    let mut secret = SecretKey::from_slice(&*bytes)?;
    let keypair = Keypair::from_secret_key(&Secp256k1::new(), &secret);
    secret.non_secure_erase();
    Ok(keypair)
}

struct DerivedAddress {
    branch: ChildNumber,
    index: ChildNumber,
    script: ScriptPublicKey,
}

fn other_addresses(account: &AccountXpub) -> Result<Vec<DerivedAddress>> {
    let mut addresses = Vec::with_capacity((2 * ADDRESS_DISCOVERY_EXTENT - 1) as usize);
    for branch_index in [0, 1] {
        let branch = ChildNumber::new(branch_index, false)?;
        let chain = account.derive_child(branch)?;
        // Receive index zero already has its own balance and signs games.
        for index in u32::from(branch_index == 0)..ADDRESS_DISCOVERY_EXTENT {
            let index = ChildNumber::new(index, false)?;
            let key = chain.derive_child(index)?;
            let script = p2pk(&key.public_key().x_only_public_key().0.serialize());
            addresses.push(DerivedAddress { branch, index, script });
        }
    }
    Ok(addresses)
}

pub async fn discover_other_coins(node: &Node, account: &AccountXpub) -> Result<Vec<Funding>> {
    let scripts = other_addresses(account)?.into_iter().map(|address| address.script).collect::<Vec<_>>();
    let mut seen = HashSet::new();
    let mut coins = Vec::new();
    for batch in scripts.chunks(64) {
        coins.extend(node.utxos(batch).await?.into_iter().filter(|coin| {
            ordinary_confirmed_coin(coin) && batch.contains(&coin.utxo.script_public_key) && seen.insert(coin.outpoint)
        }));
    }
    Ok(coins)
}

pub async fn wallet_funding(node: &Node, config: &Config, wallet: &Wallet, reserved: &[TransactionOutpoint]) -> Result<Vec<Funding>> {
    let public = pubkey(&wallet.player);
    let primary = node.funding_candidates(&public, 1, config.coinbase_maturity_daa, reserved);
    let Some(account) = wallet.account_xpub() else {
        return primary.await;
    };
    let (mut coins, mut other) = tokio::try_join!(primary, discover_other_coins(node, account))?;
    let daa = if other.iter().any(|coin| coin.utxo.is_coinbase) { Some(node.info().await?.virtual_daa_score) } else { None };
    let mut seen = coins.iter().map(|coin| coin.outpoint).collect::<HashSet<_>>();
    other.retain(|coin| {
        !reserved.contains(&coin.outpoint) && mature_wallet_coin(coin, daa, config.coinbase_maturity_daa) && seen.insert(coin.outpoint)
    });
    coins.extend(other);
    Ok(coins)
}

#[derive(Default)]
struct SpendKeys(HashMap<ScriptPublicKey, Keypair>);

impl SpendKeys {
    fn for_coins(wallet: &Wallet, coins: &[Funding], receiving: &ScriptPublicKey) -> Result<Self> {
        let mut keys = Self::default();
        let scripts =
            coins.iter().map(|coin| &coin.utxo.script_public_key).filter(|script| *script != receiving).collect::<HashSet<_>>();
        if scripts.is_empty() {
            return Ok(keys);
        }
        let account = wallet.account_xpub().ok_or("wallet has no derived addresses")?;
        let mnemonic = wallet.mnemonic.as_ref().ok_or("wallet has no recovery phrase")?;
        let private = account_private_key(mnemonic, wallet.bip39_passphrase.as_ref())?;
        for address in other_addresses(account)? {
            if scripts.contains(&address.script) {
                let key = derived_keypair(&private.derive_child(address.branch)?.derive_child(address.index)?)?;
                if p2pk(&pubkey(&key)) != address.script {
                    return Err("derived signing key does not match wallet address".into());
                }
                keys.0.insert(address.script, key);
            }
        }
        if keys.0.len() != scripts.len() {
            return Err("funding includes an address outside this wallet".into());
        }
        Ok(keys)
    }
}

impl Drop for SpendKeys {
    fn drop(&mut self) {
        for key in self.0.values_mut() {
            key.non_secure_erase();
        }
    }
}

pub fn ordinary_confirmed_coin(coin: &Funding) -> bool {
    coin.utxo.covenant_id.is_none() && coin.utxo.block_daa_score != u64::MAX
}

pub fn mature_wallet_coin(coin: &Funding, daa: Option<u64>, maturity: u64) -> bool {
    ordinary_confirmed_coin(coin)
        && (!coin.utxo.is_coinbase || daa.is_some_and(|daa| daa >= coin.utxo.block_daa_score.saturating_add(maturity)))
}

#[cfg(test)]
mod wallet_format_tests {
    use super::*;
    use kaspa_wallet_core::prelude::WalletOpenArgs;

    #[tokio::test]
    async fn rusty_kaspa_opens_pong_wallet_with_the_same_receive_address() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("pong-test.wallet");
        let wallet = Wallet::generate().unwrap();
        let password = "test wallet password";
        wallet.save_new_encrypted(&path, password).unwrap();
        let core = Arc::new(
            KaspaWallet::try_with_rpc(None, KaspaWallet::local_store().unwrap(), Some(NetworkId::new(NetworkType::Mainnet))).unwrap(),
        );
        let lock = core.guard();
        let guard = lock.lock().await;
        let filename = path.with_extension("").to_str().unwrap().to_owned();
        let args = WalletOpenArgs { account_descriptors: true, ..Default::default() };
        let accounts = core.open(&Secret::from(password), Some(filename), args, &guard).await.unwrap().unwrap();
        let identity = public_identity("mainnet", &wallet.player).unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].receive_address().as_ref().unwrap().to_string(), identity["address"]);
        let loaded = Wallet::load_with_password(&path, Some(password)).unwrap();
        assert_eq!(loaded.player, wallet.player);
        assert!(loaded.recovery_phrase() == wallet.recovery_phrase());
        assert_eq!(loaded.recovery_phrase().unwrap().split_whitespace().count(), 24);
    }

    #[test]
    fn other_address_scan_covers_receive_and_change_without_the_game_address() {
        let wallet = Wallet::generate().unwrap();
        let account = wallet.account_xpub().unwrap();
        let scripts = other_addresses(account).unwrap().into_iter().map(|address| address.script).collect::<Vec<_>>();
        assert_eq!(scripts.len(), (2 * ADDRESS_DISCOVERY_EXTENT - 1) as usize);
        assert!(!scripts.contains(&p2pk(&pubkey(&wallet.player))));
        for (branch, index, position) in [(0, 1, 0), (1, 0, (ADDRESS_DISCOVERY_EXTENT - 1) as usize)] {
            let key = account
                .derive_child(ChildNumber::new(branch, false).unwrap())
                .unwrap()
                .derive_child(ChildNumber::new(index, false).unwrap())
                .unwrap();
            assert_eq!(scripts[position], p2pk(&key.public_key().x_only_public_key().0.serialize()));
        }
    }

    #[test]
    fn imported_wallet_reopens_with_both_secrets_and_the_same_address() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("imported.wallet");
        let original = Wallet::generate().unwrap();
        let phrase = original.recovery_phrase().unwrap();
        let passphrase = "  café  ";
        let normalized_passphrase = "  cafe\u{301}  ";
        let imported = Wallet::import_mnemonic(Wallet::parse_recovery_phrase(phrase).unwrap(), passphrase).unwrap();
        assert_ne!(original.player, imported.player);
        let unprotected = Wallet::import_mnemonic(Wallet::parse_recovery_phrase(phrase).unwrap(), "").unwrap();
        assert_eq!(original.player, unprotected.player);
        assert!(Wallet::parse_recovery_phrase("abandon abandon").is_err());
        let wrong_words = ["invalidword"; 24].join(" ");
        assert!(Wallet::parse_recovery_phrase(&wrong_words).is_err());

        imported.save_new_encrypted(&path, "file password").unwrap();
        assert!(Wallet::load(&path).err().unwrap().is::<PasswordRequired>());
        assert!(Wallet::load_with_password(&path, Some("file password")).err().unwrap().is::<Bip39PassphraseRequired>());
        assert!(
            Wallet::load_with_secrets(&path, Some("file password"), Some("bad passphrase"))
                .err()
                .unwrap()
                .is::<Bip39AuthenticationFailed>()
        );
        let reopened = Wallet::load_with_secrets(&path, Some("file password"), Some(passphrase)).unwrap();
        assert_eq!(reopened.player, imported.player);
        assert!(reopened.recovery_phrase() == Some(phrase));
        assert!(reopened.bip39_passphrase() == Some(normalized_passphrase));
        assert!(original.bip39_passphrase().is_none());
    }

    #[test]
    fn released_wallets_keep_their_key_and_retired_encryption_is_rejected() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("legacy.wallet.json");
        let key = SecretKey::from_slice(&[7; 32]).unwrap();
        std::fs::write(&path, format!(r#"{{"version":1,"player_key":"{}"}}"#, key.display_secret())).unwrap();
        let wallet = Wallet::load(&path).unwrap();
        assert_eq!(wallet.player, Keypair::from_secret_key(&Secp256k1::new(), &key));
        assert!(wallet.recovery_phrase().is_none());
        std::fs::write(&path, br#"{"version":2}"#).unwrap();
        assert!(Wallet::load(&path).err().unwrap().to_string().contains("discontinued Pong encryption format"));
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
    let receiving = p2pk(&pubkey(key));
    let payment = TransactionOutput::new(amount, pay_to_address_script(destination));
    prepare_amount(config, &receiving, payment, coins, fee, |_| Ok(key), false)
}

fn prepare_amount<'a>(
    config: &Config,
    receiving: &ScriptPublicKey,
    payment: TransactionOutput,
    coins: &[Funding],
    fee: SendFee,
    key_for: impl Fn(&ScriptPublicKey) -> Result<&'a Keypair>,
    combine: bool,
) -> Result<(Transaction, u64)> {
    let amount = payment.value;
    let price = |coins: &[Funding], total: u64| {
        let build = |fee| {
            let change = total
                .checked_sub(amount)
                .and_then(|value| value.checked_sub(fee))
                .ok_or("selected coins cannot cover the send amount and fee")?;
            let mut outputs = vec![payment.clone()];
            if change > 0 {
                outputs.push(TransactionOutput::new(change, receiving.clone()));
            }
            build_wallet_transaction(coins, outputs, &key_for)
        };
        let transaction = price_send(config, fee, build).or_else(|error| {
            // Avoid a storage-expensive change output if the remainder can
            // pay the relay fee within the automatic cap.
            if let SendFee::Estimated(policy) = fee
                && let Some(remainder) = total.checked_sub(amount).filter(|r| *r > 0 && *r <= config.fee_sompi)
                && let Ok(candidate) = build(remainder)
                && super::client::relay_fee_at_rate(&candidate, config, super::fee_policy::rate_for(config, policy))
                    .is_ok_and(|minimum| remainder >= minimum)
            {
                return Ok(candidate);
            }
            Err(error)
        })?;
        let actual_fee = total - transaction.outputs.iter().map(|output| output.value).sum::<u64>();
        Ok((transaction, actual_fee))
    };

    let mut result = Err("no mature wallet coins can cover the send amount and fee".into());
    for coin in coins.iter().filter(|coin| coin.utxo.amount > amount) {
        result = price(std::slice::from_ref(coin), coin.utxo.amount);
        if result.is_ok() {
            return result;
        }
    }
    if combine {
        let mut ordered = coins.to_vec();
        ordered.sort_by_key(|coin| std::cmp::Reverse(coin.utxo.amount));
        let mut total = 0u64;
        for (index, coin) in ordered.iter().enumerate() {
            total = total.checked_add(coin.utxo.amount).ok_or("wallet balance overflow")?;
            if index > 0 && total > amount {
                result = price(&ordered[..=index], total);
                if result.is_ok() {
                    return result;
                }
            }
        }
    }
    result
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
    let script = pay_to_address_script(destination);
    Ok(build_sweep(config, &script, coins, fee, |_| Ok(key))?.0)
}

fn build_sweep<'a>(
    config: &Config,
    destination: &ScriptPublicKey,
    coins: &[Funding],
    fee: SendFee,
    key_for: impl Fn(&ScriptPublicKey) -> Result<&'a Keypair>,
) -> Result<(Transaction, u64)> {
    if coins.is_empty() {
        return Err("no mature wallet coins available to send".into());
    }
    let total = coins.iter().try_fold(0u64, |sum, coin| sum.checked_add(coin.utxo.amount).ok_or("wallet balance overflow"))?;
    let transaction = price_send(config, fee, |fee| {
        let amount = total.checked_sub(fee).filter(|amount| *amount > 0).ok_or("wallet balance cannot cover the transaction fee")?;
        build_wallet_transaction(coins, vec![TransactionOutput::new(amount, destination.clone())], &key_for)
    })?;
    let actual_fee = total - transaction.outputs[0].value;
    Ok((transaction, actual_fee))
}

fn build_wallet_transaction<'a>(
    coins: &[Funding],
    outputs: Vec<TransactionOutput>,
    key_for: impl Fn(&ScriptPublicKey) -> Result<&'a Keypair>,
) -> Result<Transaction> {
    let inputs = coins
        .iter()
        .map(|coin| {
            let mut input = TransactionInput::new(coin.outpoint, vec![], 0, 0);
            input.compute_commit = kaspa_consensus_core::mass::ComputeBudget(P2PK_COMPUTE_BUDGET).into();
            input
        })
        .collect();
    let mut transaction = Transaction::new(TX_VERSION_TOCCATA, inputs, outputs, 0, Default::default(), 0, vec![]);
    let mut mutable = MutableTransaction::new(transaction.clone());
    mutable.entries = coins.iter().map(|coin| Some(coin.utxo.clone())).collect();
    for (index, (input, coin)) in transaction.inputs.iter_mut().zip(coins).enumerate() {
        let key = key_for(&coin.utxo.script_public_key)?;
        input.signature_script = ScriptBuilder::new().add_data(&sign(&mutable, index, key))?.drain();
    }
    crate::engine::commit_storage_mass(&transaction, coins.iter().map(|coin| coin.utxo.clone()).collect())?;
    crate::engine::transaction_mass(&transaction)?;
    Ok(transaction)
}

pub async fn prepare_wallet_send(
    node: &Node,
    config: &Config,
    wallet: &Wallet,
    destination: &str,
    amount: Option<u64>,
    fee: SendFee,
) -> Result<(Transaction, u64)> {
    if wallet.account_xpub().is_none() {
        return match amount {
            Some(amount) => prepare_send_with_fee(node, config, &wallet.player, destination, amount, fee).await,
            None => prepare_send_all_with_fee(node, config, &wallet.player, destination, fee).await,
        };
    }
    if amount == Some(0) {
        return Err("send amount must be positive".into());
    }
    let destination: Address = destination.try_into().map_err(|_| "invalid destination Kaspa address")?;
    if destination.prefix != node.prefix {
        return Err("destination address network differs from the selected node".into());
    }
    // Explicit Send retains its existing reservation override.
    let mut coins = wallet_funding(node, config, wallet, &[]).await?;
    coins.sort_by_key(|coin| coin.utxo.amount);
    build_wallet_send(config, wallet, &pay_to_address_script(&destination), amount, &coins, fee)
}

fn build_wallet_send(
    config: &Config,
    wallet: &Wallet,
    destination: &ScriptPublicKey,
    amount: Option<u64>,
    coins: &[Funding],
    fee: SendFee,
) -> Result<(Transaction, u64)> {
    let receiving = p2pk(&pubkey(&wallet.player));
    let keys = SpendKeys::for_coins(wallet, coins, &receiving)?;
    let key_for = |script: &ScriptPublicKey| {
        if *script == receiving { Ok(&wallet.player) } else { keys.0.get(script).ok_or_else(|| "wallet signing key not found".into()) }
    };
    match amount {
        Some(amount) => {
            let payment = TransactionOutput::new(amount, destination.clone());
            prepare_amount(config, &receiving, payment, coins, fee, key_for, true)
        }
        None => build_sweep(config, destination, coins, fee, key_for),
    }
}

pub fn consolidate_wallet_coins(config: &Config, wallet: &Wallet, coins: &[Funding]) -> Result<(Transaction, u64)> {
    // Queue closure outputs can still be pending here, so validate their
    // type and uniqueness without requiring confirmation again.
    let mut unique = HashSet::new();
    if coins.iter().any(|coin| coin.utxo.covenant_id.is_some() || !unique.insert(coin.outpoint)) {
        return Err("consolidation requires distinct ordinary wallet outputs".into());
    }
    let destination = p2pk(&pubkey(&wallet.player));
    build_wallet_send(config, wallet, &destination, None, coins, SendFee::Estimated(super::fee_policy::policy()))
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
    fn sends_and_consolidation_sign_all_derived_inputs() {
        let wallet = Wallet::import_mnemonic(Wallet::generate().unwrap().mnemonic.take().unwrap(), "test passphrase").unwrap();
        let receiving = p2pk(&pubkey(&wallet.player));
        let addresses = other_addresses(wallet.account_xpub().unwrap()).unwrap();
        let config = Config::default();
        let destination = p2pk(&pubkey(&Wallet::generate().unwrap().player));
        let make_coin = |id, amount, script| Funding {
            outpoint: TransactionOutpoint::new(Hash::from_bytes([id; 32]), 0),
            utxo: UtxoEntry::new(amount, script, 1, false, None),
        };
        let coins = [
            make_coin(1, 400_000_000, receiving.clone()),
            make_coin(2, 500_000_000, addresses[0].script.clone()),
            make_coin(3, 600_000_000, addresses.last().unwrap().script.clone()),
        ];
        let validate = |tx: &Transaction, sources: &[Funding]| {
            assert_eq!(tx.inputs.len(), sources.len());
            let entries = tx
                .inputs
                .iter()
                .map(|input| sources.iter().find(|coin| coin.outpoint == input.previous_outpoint).unwrap().utxo.clone())
                .collect::<Vec<_>>();
            for index in 0..tx.inputs.len() {
                argent_runtime::execute_input_with_covenants(tx, entries.clone(), index).unwrap();
            }
        };
        let fee = SendFee::Manual(200_000);
        let (sweep, actual_fee) = build_wallet_send(&config, &wallet, &destination, None, &coins, fee).unwrap();
        assert_eq!(sweep.outputs, vec![TransactionOutput::new(1_500_000_000 - actual_fee, destination.clone())]);
        assert_eq!(actual_fee, 200_000);
        validate(&sweep, &coins);

        let (send, actual_fee) = build_wallet_send(&config, &wallet, &destination, Some(725_000_000), &coins, fee).unwrap();
        assert_eq!(send.outputs[0], TransactionOutput::new(725_000_000, destination));
        assert_eq!(send.outputs[1], TransactionOutput::new(375_000_000 - actual_fee, receiving.clone()));
        validate(&send, &coins[1..]);

        let (merge, actual_fee) = consolidate_wallet_coins(&config, &wallet, &coins[1..]).unwrap();
        assert_eq!(merge.outputs, vec![TransactionOutput::new(1_100_000_000 - actual_fee, receiving.clone())]);
        validate(&merge, &coins[1..]);
        assert!(consolidate_wallet_coins(&config, &wallet, &[coins[1].clone(), coins[1].clone()]).is_err());
        let (single, actual_fee) = consolidate_wallet_coins(&config, &wallet, &coins[1..2]).unwrap();
        assert_eq!(single.outputs, vec![TransactionOutput::new(500_000_000 - actual_fee, receiving)]);
        validate(&single, &coins[1..2]);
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
