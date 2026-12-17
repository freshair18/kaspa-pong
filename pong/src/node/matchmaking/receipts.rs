use super::{AcceptedClaim, LEGACY_OFFER_NETWORK, LiveOffer, PublicOffer, canonical_network, runtime};
use crate::{
    engine::{Cell, Result},
    node::rpc::Node,
};
use kaspa_consensus_core::tx::{Transaction, TransactionOutpoint};
use secp256k1::{Keypair, XOnlyPublicKey};
use serde::{Deserialize, Serialize};
use std::{
    io::Write,
    path::{Path, PathBuf},
};

/// Persist signed public terms and the output descriptor before submission.
#[derive(Clone, Serialize, Deserialize)]
pub struct Receipt {
    #[serde(default = "legacy_network")]
    network: String,
    transaction: Transaction,
    offer: Vec<u8>,
    guest: Option<[u8; 32]>,
}

#[derive(Clone)]
pub enum Refundable {
    Host(LiveOffer),
    Guest(AcceptedClaim),
}

fn legacy_network() -> String {
    LEGACY_OFFER_NETWORK.to_owned()
}

fn directory(network: &str, root: &Path, owner: XOnlyPublicKey) -> PathBuf {
    root.join("games").join(format!("arena-{network}-{owner}"))
}

impl Receipt {
    pub fn publication(transaction: Transaction, offer: &PublicOffer) -> Self {
        Self { network: offer.network.clone(), transaction, offer: offer.payload(), guest: None }
    }

    pub fn claim(transaction: Transaction, offer: &PublicOffer, guest: XOnlyPublicKey) -> Self {
        Self { network: offer.network.clone(), transaction, offer: offer.payload(), guest: Some(guest.serialize()) }
    }

    pub fn outpoint(&self) -> TransactionOutpoint {
        TransactionOutpoint::new(self.transaction.id(), 0)
    }

    pub fn is_guest(&self) -> bool {
        self.guest.is_some()
    }

    pub fn offer(&self) -> Result<PublicOffer> {
        PublicOffer::decode(&self.network, &self.offer)
    }

    pub fn transaction(&self) -> &Transaction {
        &self.transaction
    }

    pub fn save(&self, root: &Path, key: &Keypair) -> Result<()> {
        self.offer()?;
        let folder = directory(&self.network, root, key.x_only_public_key().0);
        std::fs::create_dir_all(&folder)?;
        let path = folder.join(format!("{}.json", self.transaction.id()));
        let mut temp = tempfile::NamedTempFile::new_in(&folder)?;
        temp.write_all(&serde_json::to_vec(self)?)?;
        temp.as_file().sync_all()?;
        match temp.persist_noclobber(&path) {
            Ok(_) => Ok(()),
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                let existing: Self = serde_json::from_slice(&std::fs::read(path)?)?;
                if existing.network == self.network
                    && existing.transaction == self.transaction
                    && existing.offer == self.offer
                    && existing.guest == self.guest
                {
                    Ok(())
                } else {
                    Err("another matchmaking receipt already uses this transaction ID".into())
                }
            }
            Err(error) => Err(error.error.into()),
        }
    }

    pub fn load(network: &str, root: &Path, key: &Keypair) -> Result<Vec<Self>> {
        let network = canonical_network(network)?;
        let files = match std::fs::read_dir(directory(&network, root, key.x_only_public_key().0)) {
            Ok(files) => files,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(error) => return Err(error.into()),
        };
        let mut receipts = Vec::new();
        for entry in files {
            let file = entry?;
            let path = file.path();
            if path.extension().is_some_and(|ext| ext == "json") && path.file_stem().is_some_and(|stem| stem.len() == 64) {
                let receipt: Self = serde_json::from_slice(&std::fs::read(path)?)?;
                if receipt.network != network {
                    return Err("matchmaking receipt belongs to another network".into());
                }
                receipts.push(receipt);
            }
        }
        Ok(receipts)
    }

    fn recovery_path(&self, root: &Path, key: &Keypair) -> PathBuf {
        directory(&self.network, root, key.x_only_public_key().0).join(format!("{}.refund.json", self.transaction.id()))
    }

    /// Keep the proposed recovery transaction across a lost submission response.
    pub fn record_recovery(&self, root: &Path, key: &Keypair, transaction: &Transaction) -> Result<()> {
        if !transaction.inputs.iter().any(|input| input.previous_outpoint == self.outpoint()) {
            return Err("recovery transaction does not spend this receipt".into());
        }
        let path = self.recovery_path(root, key);
        let folder = path.parent().ok_or("missing recovery folder")?;
        let mut temp = tempfile::NamedTempFile::new_in(folder)?;
        temp.write_all(&serde_json::to_vec(transaction)?)?;
        temp.as_file().sync_all()?;
        temp.persist(path)?;
        Ok(())
    }

    pub fn submitted_recovery(&self, root: &Path, key: &Keypair) -> Result<Option<Transaction>> {
        match std::fs::read(self.recovery_path(root, key)) {
            Ok(data) => Ok(Some(serde_json::from_slice(&data)?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub async fn recover(&self, node: &Node, key: &Keypair) -> Result<Option<Refundable>> {
        if node.network.to_string() != self.network {
            return Err("matchmaking receipt belongs to another network".into());
        }
        let offer = self.offer()?;
        let guest = self.guest.as_ref().map(|bytes| XOnlyPublicKey::from_slice(bytes)).transpose()?;
        let owner = guest.unwrap_or(offer.host());
        if key.x_only_public_key().0 != owner {
            return Err("matchmaking receipt belongs to another wallet".into());
        }
        let output = self.transaction.outputs.first().ok_or("matchmaking receipt has no output")?;
        let id = output.covenant.ok_or("matchmaking receipt has no covenant")?.covenant_id;
        let outpoint = self.outpoint();
        let mut state = offer.state()?;
        let actor = if let Some(guest) = guest {
            if output.value != offer.wager()? {
                return Err("matchmaking receipt has the wrong stake".into());
            }
            state.insert("guest".into(), argent_runtime::ArtifactValue::Bytes(guest.serialize().to_vec()));
            "PublicClaim"
        } else {
            "PublicOffer"
        };
        let expected = runtime()?.covenant_utxo(actor, state.clone(), output.value, 0, false, Some(id))?;
        if expected.script_public_key != output.script_public_key {
            return Err("matchmaking receipt does not match the covenant".into());
        }
        let Some(coin) =
            node.utxos(std::slice::from_ref(&output.script_public_key)).await?.into_iter().find(|coin| coin.outpoint == outpoint)
        else {
            return Ok(None);
        };
        if coin.utxo.block_daa_score == u64::MAX {
            return Ok(None);
        }
        if coin.utxo.amount != output.value
            || coin.utxo.covenant_id != Some(id)
            || coin.utxo.script_public_key != output.script_public_key
            || coin.utxo.is_coinbase
        {
            return Err("live matchmaking output does not match the receipt".into());
        }
        let expiry = offer.expiry_daa();
        Ok(Some(match guest {
            Some(guest) => Refundable::Guest(AcceptedClaim {
                network: offer.network.clone(),
                offer: self.transaction.inputs.first().ok_or("claim receipt has no offer input")?.previous_outpoint,
                cell: Cell { outpoint, utxo: coin.utxo, state },
                host: offer.host(),
                guest,
                expiry,
                tag: offer.tag,
            }),
            None => Refundable::Host(LiveOffer(Cell { outpoint, utxo: coin.utxo, state: offer })),
        }))
    }
}

impl Refundable {
    pub fn outpoint(&self) -> TransactionOutpoint {
        match self {
            Self::Host(offer) => offer.cell().outpoint,
            Self::Guest(claim) => claim.outpoint(),
        }
    }

    pub fn amount(&self) -> u64 {
        match self {
            Self::Host(offer) => offer.cell().utxo.amount,
            Self::Guest(claim) => claim.cell.utxo.amount,
        }
    }

    pub fn expiry(&self) -> Option<u64> {
        match self {
            Self::Host(_) => None,
            Self::Guest(claim) => Some(claim.expiry),
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Host(_) => "Withdraw offer",
            Self::Guest(_) => "Refund claim",
        }
    }

    pub fn transaction(&self, key: &Keypair, daa: u64, fee: u64) -> Result<Transaction> {
        match self {
            Self::Host(offer) => offer.withdraw(key, fee),
            Self::Guest(claim) => claim.refund(key, daa, fee),
        }
    }
}
