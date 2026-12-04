use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use bdk_esplora::esplora_client;
use bdk_esplora::EsploraAsyncExt;
use bdk_wallet::chain::ChainPosition;
use bdk_wallet::rusqlite::Connection;
use bdk_wallet::template::{Bip84, DescriptorTemplate};
use bdk_wallet::{KeychainKind, PersistedWallet, Wallet, WalletPersister};
use bitcoin::bip32::Xpriv;
use bitcoin::{Address, Amount, FeeRate, Network, NetworkKind};

use crate::wallet::seed::{mnemonic_to_seed, validate_mnemonic};

#[derive(Debug, Clone, serde::Serialize)]
pub struct OnchainTxSummary {
    pub txid: String,
    pub amount_sats: i64,
    pub kind: String,
    pub confirmations: Option<u32>,
    pub timestamp: Option<u64>,
}

#[derive(Debug, thiserror::Error)]
pub enum OnchainError {
    #[error("invalid mnemonic: {0}")]
    InvalidMnemonic(String),
    #[error("bdk error: {0}")]
    Bdk(String),
    #[error("bitcoin error: {0}")]
    Bitcoin(String),
    #[error("esplora error: {0}")]
    Esplora(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

pub type SharedWallet = Arc<tokio::sync::Mutex<PersistedWallet<Connection>>>;

pub(crate) fn build_descriptors(
    mnemonic: &str,
    passphrase: Option<&str>,
    network: Network,
) -> Result<
    (
        bdk_wallet::descriptor::ExtendedDescriptor,
        bdk_wallet::miniscript::descriptor::KeyMap,
        bdk_wallet::descriptor::ExtendedDescriptor,
        bdk_wallet::miniscript::descriptor::KeyMap,
    ),
    OnchainError,
> {
    let mnemonic =
        validate_mnemonic(mnemonic).map_err(|e| OnchainError::InvalidMnemonic(e.to_string()))?;
    let seed = mnemonic_to_seed(&mnemonic, passphrase);
    let xprv = Xpriv::new_master(network, seed.as_ref())
        .map_err(|e| OnchainError::Bitcoin(e.to_string()))?;

    let network_kind = NetworkKind::from(network);
    let (descriptor, descriptor_keymap, _) = Bip84(xprv, KeychainKind::External)
        .build(network_kind)
        .map_err(|e| OnchainError::Bdk(e.to_string()))?;
    let (change_descriptor, change_keymap, _) = Bip84(xprv, KeychainKind::Internal)
        .build(network_kind)
        .map_err(|e| OnchainError::Bdk(e.to_string()))?;

    Ok((
        descriptor,
        descriptor_keymap,
        change_descriptor,
        change_keymap,
    ))
}

/// Persist any staged changes of an in-memory wallet to the SQLite store.
///
/// This should be called after operations that mutate the wallet's internal state
/// (address derivation, sync, transaction creation).
pub fn persist_wallet(
    wallet: &mut PersistedWallet<Connection>,
    db_path: &Path,
) -> Result<(), OnchainError> {
    if db_path.parent().is_some() && !db_path.parent().unwrap().exists() {
        std::fs::create_dir_all(db_path.parent().unwrap())?;
    }
    let mut conn = Connection::open(db_path).map_err(|e| OnchainError::Bdk(e.to_string()))?;
    // Initialize schema and load any existing changeset (ignored here).
    let _ = Connection::initialize(&mut conn).map_err(|e| OnchainError::Bdk(e.to_string()))?;
    if let Some(changeset) = wallet.take_staged() {
        Connection::persist(&mut conn, &changeset).map_err(|e| OnchainError::Bdk(e.to_string()))?;
    }
    Ok(())
}

/// Create or load a persisted BIP84 SegWit wallet from a BIP39 mnemonic.
///
/// If a SQLite database already exists at `db_path`, the wallet is loaded from it
/// so that address indexes and UTXOs survive application restarts.
// bdk_wallet 3.2 (version imposed by Bark 0.9) deprecates the in-wallet keymap
// (`extract_keys`, `keymap`) in favour of caller-owned signers. Moving to that
// API is a rewrite of the signing path, out of scope here; behaviour is unchanged.
#[allow(deprecated)]
pub fn create_wallet(
    mnemonic: &str,
    passphrase: Option<&str>,
    network: Network,
    db_path: &Path,
) -> Result<PersistedWallet<Connection>, OnchainError> {
    let (descriptor, descriptor_keymap, change_descriptor, change_keymap) =
        build_descriptors(mnemonic, passphrase, network)?;

    if db_path.parent().is_some() && !db_path.parent().unwrap().exists() {
        std::fs::create_dir_all(db_path.parent().unwrap())?;
    }
    let mut conn = Connection::open(db_path).map_err(|e| OnchainError::Bdk(e.to_string()))?;

    // Try to load an existing persisted wallet first.
    let loaded = Wallet::load()
        .descriptor(KeychainKind::External, Some(descriptor.to_string()))
        .descriptor(KeychainKind::Internal, Some(change_descriptor.to_string()))
        .extract_keys()
        .check_network(network)
        .load_wallet(&mut conn)
        .map_err(|e| OnchainError::Bdk(e.to_string()))?;

    if let Some(wallet) = loaded {
        return Ok(wallet);
    }

    // No existing wallet: create a fresh one and persist the initial changeset.
    let wallet = Wallet::create(descriptor, change_descriptor)
        .network(network)
        .keymap(KeychainKind::External, descriptor_keymap)
        .keymap(KeychainKind::Internal, change_keymap)
        .create_wallet(&mut conn)
        .map_err(|e| OnchainError::Bdk(e.to_string()))?;

    Ok(wallet)
}

/// Return the next *unused* receiving address and persist the index.
///
/// Uses `next_unused_address` rather than always revealing a fresh one: if the
/// current address has not yet received funds it is returned again, so rapid
/// double-clicks no longer burn through (and skip) BIP32 indexes. A new index is
/// only revealed once the previous address has been used on-chain.
pub async fn get_new_address(
    wallet: &SharedWallet,
    db_path: &Path,
) -> Result<String, OnchainError> {
    let mut wallet = wallet.lock().await;
    let address_info = wallet.next_unused_address(KeychainKind::External);
    persist_wallet(&mut wallet, db_path)?;
    Ok(address_info.address.to_string())
}

/// Get the wallet's current balance.
pub async fn get_balance(wallet: &SharedWallet) -> Result<bdk_wallet::Balance, OnchainError> {
    let wallet = wallet.lock().await;
    Ok(wallet.balance())
}

/// Ordered list of Esplora endpoints to try for a given network. The first that
/// responds is used; the rest act as fallbacks so a single provider outage does
/// not make the wallet inoperant.
pub fn esplora_endpoints(network: Network) -> Vec<&'static str> {
    match network {
        Network::Bitcoin => vec!["https://blockstream.info/api", "https://mempool.space/api"],
        Network::Testnet => vec![
            "https://blockstream.info/testnet/api",
            "https://mempool.space/testnet/api",
        ],
        Network::Signet => vec![
            "https://mutinynet.com/api",
            "https://mempool.space/signet/api",
        ],
        Network::Regtest => vec!["http://localhost:3002"],
        _ => vec!["https://mutinynet.com/api"],
    }
}

/// Build an Esplora client for a specific endpoint URL.
pub fn esplora_client_for(url: &str) -> Result<esplora_client::AsyncClient, OnchainError> {
    esplora_client::Builder::new(url)
        .build_async()
        .map_err(|e| OnchainError::Esplora(e.to_string()))
}

/// Create an Esplora client for the given network (first/primary endpoint).
#[allow(dead_code)]
pub fn esplora_client(network: Network) -> Result<esplora_client::AsyncClient, OnchainError> {
    let url = esplora_endpoints(network)
        .into_iter()
        .next()
        .ok_or_else(|| OnchainError::Esplora("no esplora endpoint configured".into()))?;
    esplora_client_for(url)
}

/// Sync the wallet with Esplora and persist the resulting changes. Tries each
/// endpoint in turn so a single provider being down does not break syncing.
pub async fn sync_wallet(wallet: &SharedWallet, db_path: &Path) -> Result<(), OnchainError> {
    let network = {
        let wallet = wallet.lock().await;
        wallet.network()
    };

    let endpoints = esplora_endpoints(network);
    let mut last_err: Option<OnchainError> = None;

    for url in &endpoints {
        let client = match esplora_client_for(url) {
            Ok(c) => c,
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        };

        // Rebuild the scan request per attempt (full_scan consumes it).
        let request = {
            let wallet = wallet.lock().await;
            wallet.start_full_scan()
        };

        match client.full_scan(request, 5, 1).await {
            Ok(response) => {
                let mut wallet = wallet.lock().await;
                wallet
                    .apply_update(response)
                    .map_err(|e| OnchainError::Bdk(e.to_string()))?;
                persist_wallet(&mut wallet, db_path)?;
                return Ok(());
            }
            Err(e) => {
                log::warn!("esplora sync via {url} failed: {e}");
                last_err = Some(OnchainError::Esplora(e.to_string()));
            }
        }
    }

    Err(last_err.unwrap_or_else(|| OnchainError::Esplora("no esplora endpoint available".into())))
}

/// Fee rates above this are refused outright: no legitimate send needs it, and
/// a typo ("1000" for "10") would otherwise cost a large share of the amount.
pub const MAX_FEE_RATE_SAT_VB: u64 = 1_000;
/// Above this rate the send needs an explicit "I accept this high fee".
pub const HIGH_FEE_RATE_SAT_VB: u64 = 200;
/// Fees above this share of the amount (basis points, 500 = 5 %) need an
/// explicit "I accept this high fee".
pub const HIGH_FEE_SHARE_BPS: u64 = 500;

/// Fee policy for an on-chain send. `Err` = refused whatever the user says;
/// `Ok(Some(warning))` = allowed only with an explicit confirmation of the
/// warning; `Ok(None)` = normal.
pub fn check_fee(
    amount_sats: u64,
    fee_sats: u64,
    fee_rate_sat_vb: u64,
) -> Result<Option<String>, String> {
    if fee_rate_sat_vb == 0 {
        return Err("le taux de frais doit être d'au moins 1 sat/vB".into());
    }
    if fee_rate_sat_vb > MAX_FEE_RATE_SAT_VB {
        return Err(format!(
            "taux de frais refusé : {fee_rate_sat_vb} sat/vB dépasse le plafond de \
             {MAX_FEE_RATE_SAT_VB} sat/vB (faute de frappe ?)"
        ));
    }
    let share_high =
        u128::from(fee_sats) * 10_000 > u128::from(amount_sats) * u128::from(HIGH_FEE_SHARE_BPS);
    if fee_rate_sat_vb > HIGH_FEE_RATE_SAT_VB || share_high {
        let pct = if amount_sats == 0 {
            100.0
        } else {
            fee_sats as f64 * 100.0 / amount_sats as f64
        };
        return Ok(Some(format!(
            "frais élevés : {fee_sats} sat ({pct:.1} % du montant) à {fee_rate_sat_vb} sat/vB"
        )));
    }
    Ok(None)
}

/// What the user confirms before an on-chain send.
#[derive(Debug, Clone, serde::Serialize)]
pub struct OnchainSendPreview {
    pub address: String,
    pub network: String,
    pub amount_sats: u64,
    pub fee_sats: u64,
    pub fee_rate_sat_vb: u64,
    pub total_sats: u64,
    pub inputs: usize,
    /// Set when the fee is high: the send then needs `allow_high_fee`.
    pub high_fee_warning: Option<String>,
}

/// Parse and check the destination and amount, then build an unsigned PSBT.
async fn build_unsigned(
    wallet: &SharedWallet,
    address: &str,
    amount_sats: u64,
    fee_rate: u64,
) -> Result<(bitcoin::Psbt, Network), OnchainError> {
    let network = {
        let wallet = wallet.lock().await;
        wallet.network()
    };
    let address = Address::from_str(address.trim())
        .map_err(|e| OnchainError::Bitcoin(e.to_string()))?
        .require_network(network)
        .map_err(|e| OnchainError::Bitcoin(e.to_string()))?;
    if amount_sats > Amount::MAX_MONEY.to_sat() {
        return Err(OnchainError::Bitcoin("amount exceeds maximum".into()));
    }
    if fee_rate == 0 || fee_rate > MAX_FEE_RATE_SAT_VB {
        return Err(OnchainError::Bdk(
            check_fee(amount_sats, 0, fee_rate)
                .err()
                .unwrap_or_default(),
        ));
    }
    let amount = Amount::from_sat(amount_sats);

    // Pre-flight balance check so the user gets a clear "insufficient funds"
    // message instead of a generic BDK coin-selection error. Fees are added on
    // top of `amount`, so this rejects the obvious case where the amount alone
    // already exceeds the spendable balance; build_tx still enforces amount+fee.
    {
        let wallet = wallet.lock().await;
        let available = wallet.balance().total();
        if amount > available {
            return Err(OnchainError::Bdk(format!(
                "insufficient funds: spendable {} sat is less than amount {} sat (plus fees)",
                available.to_sat(),
                amount_sats
            )));
        }
    }

    let psbt = {
        let mut wallet = wallet.lock().await;
        let mut builder = wallet.build_tx();
        let fee_rate = FeeRate::from_sat_per_vb(fee_rate)
            .ok_or_else(|| OnchainError::Bdk("invalid fee rate".into()))?;
        builder
            .add_recipient(address.script_pubkey(), amount)
            .fee_rate(fee_rate);
        builder
            .finish()
            .map_err(|e| OnchainError::Bdk(e.to_string()))?
    };
    Ok((psbt, network))
}

/// Build (without signing or broadcasting) the transaction `send_to_address`
/// would create, and report its real fee.
pub async fn preview_send(
    wallet: &SharedWallet,
    address: &str,
    amount_sats: u64,
    fee_rate: u64,
) -> Result<OnchainSendPreview, OnchainError> {
    let (psbt, network) = build_unsigned(wallet, address, amount_sats, fee_rate).await?;
    let fee_sats = psbt
        .fee()
        .map_err(|e| OnchainError::Bdk(e.to_string()))?
        .to_sat();
    // build_tx marked the change address as used: release it, nothing was sent.
    {
        let mut wallet = wallet.lock().await;
        for out in &psbt.unsigned_tx.output {
            if let Some((keychain, index)) = wallet.derivation_of_spk(out.script_pubkey.clone()) {
                if keychain == KeychainKind::Internal {
                    wallet.unmark_used(keychain, index);
                }
            }
        }
    }
    let high_fee_warning = check_fee(amount_sats, fee_sats, fee_rate).map_err(OnchainError::Bdk)?;
    Ok(OnchainSendPreview {
        address: address.trim().to_string(),
        network: network.to_string(),
        amount_sats,
        fee_sats,
        fee_rate_sat_vb: fee_rate,
        total_sats: amount_sats.saturating_add(fee_sats),
        inputs: psbt.unsigned_tx.input.len(),
        high_fee_warning,
    })
}

/// Send on-chain sats to a Bitcoin address and persist the resulting changes.
///
/// `max_fee_sats` is the fee the user confirmed (from [`preview_send`]): the
/// transaction is not signed if its real fee is higher. A high fee (see
/// [`check_fee`]) also needs `allow_high_fee`.
pub async fn send_to_address(
    wallet: &SharedWallet,
    db_path: &Path,
    address: &str,
    amount_sats: u64,
    fee_rate: u64,
    max_fee_sats: u64,
    allow_high_fee: bool,
) -> Result<String, OnchainError> {
    let (mut psbt, network) = build_unsigned(wallet, address, amount_sats, fee_rate).await?;
    let fee_sats = psbt
        .fee()
        .map_err(|e| OnchainError::Bdk(e.to_string()))?
        .to_sat();
    let refusal = if fee_sats > max_fee_sats {
        Some(format!(
            "frais réels {fee_sats} sat supérieurs aux frais confirmés {max_fee_sats} sat : \
             rien n'a été envoyé, refais le récapitulatif"
        ))
    } else {
        match check_fee(amount_sats, fee_sats, fee_rate) {
            Err(e) => Some(e),
            Ok(Some(w)) if !allow_high_fee => Some(format!(
                "{w} : confirmation explicite requise, rien n'a été envoyé"
            )),
            Ok(_) => None,
        }
    };
    if let Some(reason) = refusal {
        let mut w = wallet.lock().await;
        for out in &psbt.unsigned_tx.output {
            if let Some((keychain, index)) = w.derivation_of_spk(out.script_pubkey.clone()) {
                if keychain == KeychainKind::Internal {
                    w.unmark_used(keychain, index);
                }
            }
        }
        return Err(OnchainError::Bdk(reason));
    }

    {
        let wallet = wallet.lock().await;
        // Deprecated in bdk_wallet 3.2 (imposed by Bark 0.9): see create_wallet.
        #[allow(deprecated)]
        wallet
            .sign(&mut psbt, bdk_wallet::SignOptions::default())
            .map_err(|e| OnchainError::Bdk(e.to_string()))?;
    }

    let tx = psbt
        .extract_tx()
        .map_err(|e| OnchainError::Bdk(e.to_string()))?;
    let txid = tx.compute_txid().to_string();

    // Broadcast via the first endpoint that accepts the transaction.
    let mut broadcast_err: Option<String> = None;
    let mut broadcasted = false;
    for url in &esplora_endpoints(network) {
        let client = match esplora_client_for(url) {
            Ok(c) => c,
            Err(e) => {
                broadcast_err = Some(e.to_string());
                continue;
            }
        };
        match client.broadcast(&tx).await {
            Ok(_) => {
                broadcasted = true;
                break;
            }
            Err(e) => {
                log::warn!("esplora broadcast via {url} failed: {e}");
                broadcast_err = Some(e.to_string());
            }
        }
    }
    if !broadcasted {
        return Err(OnchainError::Esplora(
            broadcast_err.unwrap_or_else(|| "broadcast failed on all endpoints".into()),
        ));
    }

    {
        let mut wallet = wallet.lock().await;
        persist_wallet(&mut wallet, db_path)?;
    }

    Ok(txid)
}

/// Parse a Bitcoin address string.
#[allow(dead_code)]
pub fn parse_address(address: &str, network: Network) -> Result<Address, OnchainError> {
    Address::from_str(address)
        .map_err(|e| OnchainError::Bitcoin(e.to_string()))?
        .require_network(network)
        .map_err(|e| OnchainError::Bitcoin(e.to_string()))
}

/// List the wallet's on-chain transaction history.
pub async fn get_transaction_history(
    wallet: &SharedWallet,
) -> Result<Vec<OnchainTxSummary>, OnchainError> {
    let wallet = wallet.lock().await;
    let tip_height = wallet.local_chain().tip().height();

    let history: Vec<OnchainTxSummary> = wallet
        .transactions()
        .map(|tx| {
            let txid = tx.tx_node.compute_txid().to_string();

            // Amounts our inputs spent and our outputs received. `get_utxo` only
            // sees *unspent* outputs, so it reported 0 sent for every send.
            let (sent, received) = wallet.sent_and_received(&tx.tx_node.tx);
            let (sent, received) = (sent.to_sat(), received.to_sat());

            let net = received as i64 - sent as i64;
            let kind = if net > 0 {
                "receive"
            } else if net < 0 {
                "send"
            } else {
                "self"
            };

            let (confirmations, timestamp) = match &tx.chain_position {
                ChainPosition::Confirmed { anchor, .. } => {
                    let confs = if tip_height >= anchor.block_id.height {
                        Some(tip_height - anchor.block_id.height + 1)
                    } else {
                        Some(0)
                    };
                    (confs, Some(anchor.confirmation_time))
                }
                ChainPosition::Unconfirmed { .. } => (Some(0), None),
            };

            OnchainTxSummary {
                txid,
                amount_sats: net,
                kind: kind.into(),
                confirmations,
                timestamp,
            }
        })
        .collect();

    Ok(history)
}

/// Validate an address belongs to the wallet's network.
#[allow(dead_code)]
pub fn validate_address(address: &str, network: Network) -> Result<bool, OnchainError> {
    match parse_address(address, network) {
        Ok(_) => Ok(true),
        Err(_) => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    const TEST_MNEMONIC: &str =
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    #[test]
    fn fee_policy_refuses_typos_and_flags_high_fees() {
        // Normal: 10 sat/vB, 1 410 sat on 100 000 sat.
        assert_eq!(check_fee(100_000, 1_410, 10), Ok(None));
        // Zero or above the hard cap: refused.
        assert!(check_fee(100_000, 0, 0).is_err());
        assert!(check_fee(100_000, 141_000, 1_001).is_err());
        // "1000" instead of "10": at the cap, needs explicit confirmation.
        assert!(check_fee(100_000, 141_000, 1_000).unwrap().is_some());
        // Above the high-rate threshold, even if small compared to the amount.
        assert!(check_fee(100_000_000, 30_000, 201).unwrap().is_some());
        // Fee above 5 % of the amount at a normal rate.
        assert!(check_fee(10_000, 501, 3).unwrap().is_some());
        assert_eq!(check_fee(10_000, 500, 3), Ok(None));
    }

    fn tmp_db() -> PathBuf {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir()
            .join(format!("ark-onchain-test-{ts}"))
            .join("wallet.db")
    }

    /// Give the wallet one confirmed output of `sats` on its external keychain.
    fn fund(w: &mut Wallet, sats: u64, height: u32) {
        use bdk_wallet::chain::{BlockId, ConfirmationBlockTime};
        use bitcoin::hashes::Hash;
        use bitcoin::{
            transaction, BlockHash, OutPoint, ScriptBuf, Sequence, TxIn, TxOut, Txid, Witness,
        };
        let spk = w
            .reveal_next_address(KeychainKind::External)
            .address
            .script_pubkey();
        let tx = bitcoin::Transaction {
            version: transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(Txid::all_zeros(), height),
                script_sig: ScriptBuf::new(),
                sequence: Sequence::MAX,
                witness: Witness::new(),
            }],
            output: vec![TxOut {
                value: Amount::from_sat(sats),
                script_pubkey: spk,
            }],
        };
        let block = BlockId {
            height,
            hash: BlockHash::all_zeros(),
        };
        let cp = w.latest_checkpoint().insert(block);
        let mut update = bdk_wallet::Update {
            chain: Some(cp),
            ..Default::default()
        };
        update.tx_update.txs.push(Arc::new(tx.clone()));
        update.tx_update.anchors.insert((
            ConfirmationBlockTime {
                block_id: block,
                confirmation_time: 0,
            },
            tx.compute_txid(),
        ));
        w.apply_update(update).unwrap();
    }

    #[test]
    fn preview_reports_real_fee_and_send_refuses_unconfirmed_fees() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(preview_and_refusals());
    }

    async fn preview_and_refusals() {
        let db = tmp_db();
        let mut w = create_wallet(TEST_MNEMONIC, None, Network::Signet, &db).unwrap();
        fund(&mut w, 1_000_000, 100);
        let dest = w
            .reveal_next_address(KeychainKind::External)
            .address
            .to_string();
        let shared: SharedWallet = Arc::new(tokio::sync::Mutex::new(w));

        let p = preview_send(&shared, &dest, 50_000, 10).await.unwrap();
        assert_eq!(p.network, "signet");
        assert_eq!(p.amount_sats, 50_000);
        assert_eq!(p.inputs, 1);
        // 1 P2WPKH input, 2 P2WPKH outputs ≈ 141 vB at 10 sat/vB.
        assert!((1_300..=1_500).contains(&p.fee_sats), "fee {}", p.fee_sats);
        assert_eq!(p.total_sats, 50_000 + p.fee_sats);
        assert!(p.high_fee_warning.is_none());
        // The preview released the change address it reserved.
        assert_eq!(
            shared
                .lock()
                .await
                .next_unused_address(KeychainKind::Internal)
                .index,
            0
        );

        // Real fee above the confirmed one: refused before signing/broadcast.
        let e = send_to_address(&shared, &db, &dest, 50_000, 10, p.fee_sats - 1, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("frais réels"), "{e}");

        // "1000" typed for "10": high fee, refused without explicit confirmation.
        let hp = preview_send(&shared, &dest, 10_000, 1_000).await.unwrap();
        assert!(hp.high_fee_warning.is_some());
        let e = send_to_address(&shared, &db, &dest, 10_000, 1_000, hp.fee_sats, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("confirmation explicite"), "{e}");
        // Above the hard cap: refused even at preview.
        assert!(preview_send(&shared, &dest, 10_000, 1_001).await.is_err());

        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn history_shows_sends_as_sends() {
        let db = tmp_db();
        let mut w = create_wallet(TEST_MNEMONIC, None, Network::Signet, &db).unwrap();
        fund(&mut w, 1_000_000, 100);
        // An address that is not ours.
        let (other, _, _, _) = build_descriptors(
            "legal winner thank year wave sausage worth useful legal winner thank yellow",
            None,
            Network::Signet,
        )
        .unwrap();
        let other = bdk_wallet::Wallet::create_single(other)
            .network(Network::Signet)
            .create_wallet_no_persist()
            .unwrap()
            .peek_address(KeychainKind::External, 0)
            .address;
        let mut b = w.build_tx();
        b.add_recipient(other.script_pubkey(), Amount::from_sat(50_000))
            .fee_rate(FeeRate::from_sat_per_vb(10).unwrap());
        let mut psbt = b.finish().unwrap();
        #[allow(deprecated)]
        w.sign(&mut psbt, bdk_wallet::SignOptions::default())
            .unwrap();
        let fee = psbt.fee().unwrap().to_sat();
        let tx = psbt.extract_tx().unwrap();
        let send_txid = tx.compute_txid().to_string();
        w.apply_unconfirmed_txs([(tx, 1)]);
        let shared: SharedWallet = Arc::new(tokio::sync::Mutex::new(w));

        let history = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(get_transaction_history(&shared))
            .unwrap();
        assert_eq!(history.len(), 2);
        let send = history.iter().find(|h| h.txid == send_txid).unwrap();
        assert_eq!(send.kind, "send");
        assert_eq!(send.amount_sats, -(50_000 + fee as i64));
        let recv = history.iter().find(|h| h.txid != send_txid).unwrap();
        assert_eq!(recv.kind, "receive");
        assert_eq!(recv.amount_sats, 1_000_000);

        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn test_create_wallet_persists_and_loads_address_index() {
        let db = tmp_db();

        // Create a fresh wallet and reveal the first receiving address.
        let mut wallet = create_wallet(TEST_MNEMONIC, None, Network::Signet, &db).unwrap();
        let first = wallet.reveal_next_address(KeychainKind::External);
        assert_eq!(first.index, 0);
        persist_wallet(&mut wallet, &db).unwrap();
        drop(wallet);

        // Re-open the same database: the previously revealed index must be restored.
        let mut wallet2 = create_wallet(TEST_MNEMONIC, None, Network::Signet, &db).unwrap();
        let next = wallet2.reveal_next_address(KeychainKind::External);
        assert_eq!(next.index, 1);

        // Cleanup.
        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }

    #[test]
    fn test_persist_wallet_idempotent_when_no_changes() {
        let db = tmp_db();
        let mut wallet = create_wallet(TEST_MNEMONIC, None, Network::Signet, &db).unwrap();
        persist_wallet(&mut wallet, &db).unwrap();
        persist_wallet(&mut wallet, &db).unwrap();
        let _ = std::fs::remove_dir_all(db.parent().unwrap());
    }
}
