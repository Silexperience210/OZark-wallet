//! Expose OZark's own on-chain wallet (BDK, BIP84) to Bark.
//!
//! bark-wallet 0.9 takes an on-chain wallet through
//! [`bark::onchain::OnchainWalletTrait`]. With it, Bark can fee-bump the
//! zero-fee exit transactions of a unilateral exit (CPFP on their P2A anchor)
//! and board funds from the user's on-chain balance. Before this, OZark gave
//! Bark no on-chain wallet at all, so an exit stopped at
//! `AwaitingCpfpBroadcast` and never reached the chain.
//!
//! This bridge reuses the very same BDK wallet and SQLite file as the rest
//! of OZark (`ozark-onchain.db`): no second wallet, no second set of
//! addresses. Signing keys are rebuilt from the mnemonic for both keychains
//! (receive and change), because a CPFP child may spend change outputs.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use bark::chain::ChainSource;
use bark::onchain::{CpfpError, MakeCpfpFees, OnchainWalletTrait};
use bdk_wallet::chain::ChainPosition;
use bdk_wallet::miniscript::descriptor::DescriptorSecretKey;
use bdk_wallet::signer::{
    SignerContext, SignerId, SignerOrdering, SignerWrapper, SignersContainer,
};
use bdk_wallet::{KeychainKind, TxOrdering};
use bitcoin::{Address, Amount, FeeRate, Network, Psbt, Script, Transaction, Txid};
use bitcoin_ext::bdk::{CpfpInternalError, WalletExt};
use bitcoin_ext::rpc::{Auth, BitcoinRpcClient};

use crate::onchain::wallet::{build_descriptors, persist_wallet, sync_wallet, SharedWallet};

/// Minimum age of a locally-unconfirmed tx before a bitcoind sync may evict
/// it for being absent from the node's mempool (same rule as Bark's own BDK
/// wallet: a freshly signed CPFP must not be handed back to coin selection).
const EVICTION_GRACE_SECS: u64 = 30;

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// How the on-chain wallet finds its transactions.
pub enum OnchainSync {
    /// OZark's existing Esplora sync (`onchain::sync_wallet`), unchanged.
    Esplora,
    /// A bitcoind node, used when the Ark configuration points Bark at one.
    Bitcoind(BitcoinRpcClient),
}

impl OnchainSync {
    pub fn bitcoind(url: &str, auth: Auth) -> Result<Self, String> {
        BitcoinRpcClient::new(url, auth)
            .map(OnchainSync::Bitcoind)
            .map_err(|e| format!("bitcoind rpc client: {e}"))
    }
}

pub struct OzarkOnchain {
    wallet: SharedWallet,
    db_path: PathBuf,
    signers: SignersContainer,
    sync: OnchainSync,
}

/// Build one signer container holding the keys of both BIP84 keychains.
///
/// Both xprvs share the master fingerprint, so `SignersContainer::build`
/// alone would key them identically; the change keys get a distinct ordering.
fn build_signers(mnemonic: &str, network: Network) -> Result<SignersContainer, String> {
    let (desc, keymap, _change_desc, change_keymap) =
        build_descriptors(mnemonic, None, network).map_err(|e| e.to_string())?;
    let secp = bitcoin::secp256k1::Secp256k1::new();
    let mut signers = SignersContainer::build(keymap, &desc, &secp);
    for (_, secret) in change_keymap {
        match secret {
            DescriptorSecretKey::XPrv(xprv) => {
                // Same id as SignersContainer::build: the origin fingerprint.
                let fingerprint = xprv
                    .origin
                    .as_ref()
                    .map(|(fp, _)| *fp)
                    .unwrap_or_else(|| xprv.xkey.fingerprint(&secp));
                signers.add_external(
                    SignerId::from(fingerprint),
                    SignerOrdering(1),
                    Arc::new(SignerWrapper::new(xprv, SignerContext::Segwitv0)),
                );
            }
            _ => return Err("unexpected change key type in BIP84 descriptor".into()),
        }
    }
    Ok(signers)
}

impl OzarkOnchain {
    pub fn new(
        wallet: SharedWallet,
        db_path: PathBuf,
        mnemonic: &str,
        network: Network,
        sync: OnchainSync,
    ) -> Result<Self, String> {
        Ok(Self {
            wallet,
            db_path,
            signers: build_signers(mnemonic, network)?,
            sync,
        })
    }

    fn sign_opts() -> bdk_wallet::SignOptions {
        #[allow(deprecated)]
        bdk_wallet::SignOptions {
            trust_witness_utxo: true,
            ..Default::default()
        }
    }

    async fn persist(&self) -> anyhow::Result<()> {
        let mut w = self.wallet.lock().await;
        persist_wallet(&mut w, &self.db_path).map_err(|e| anyhow::anyhow!(e.to_string()))
    }

    async fn sync_bitcoind(&self, rpc: &BitcoinRpcClient) -> anyhow::Result<()> {
        let (prev_tip, unconfirmed) = {
            let w = self.wallet.lock().await;
            let unconfirmed: Vec<Arc<Transaction>> = w
                .transactions()
                .filter(|t| t.chain_position.is_unconfirmed())
                .map(|t| t.tx_node.tx.clone())
                .collect();
            (w.latest_checkpoint(), unconfirmed)
        };
        let rpc = rpc.clone();
        // The emitter is blocking; run it off the async runtime.
        let (blocks, mempool) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let mut emitter = bdk_bitcoind_rpc::Emitter::new(&rpc, prev_tip, 0, unconfirmed);
            let mut blocks = Vec::new();
            while let Some(b) = emitter.next_block()? {
                blocks.push(b);
            }
            let mempool = emitter.mempool()?;
            Ok((blocks, mempool))
        })
        .await
        .context("bitcoind sync task panicked")??;

        let mut w = self.wallet.lock().await;
        for b in blocks {
            let height = b.block_height();
            w.apply_block_connected_to(&b.block, height, b.connected_to())?;
        }
        let now = now_secs();
        let recent: std::collections::HashSet<Txid> = w
            .transactions()
            .filter_map(|t| match t.chain_position {
                ChainPosition::Unconfirmed {
                    last_seen: Some(seen),
                    ..
                } if now.saturating_sub(seen) < EVICTION_GRACE_SECS => Some(t.tx_node.txid),
                _ => None,
            })
            .collect();
        w.apply_evicted_txs(
            mempool
                .evicted
                .into_iter()
                .filter(|(txid, _)| !recent.contains(txid)),
        );
        w.apply_unconfirmed_txs(mempool.update);
        persist_wallet(&mut w, &self.db_path).map_err(|e| anyhow::anyhow!(e.to_string()))
    }
}

fn cpfp_error(e: CpfpInternalError) -> CpfpError {
    match e {
        CpfpInternalError::InsufficientConfirmedFunds(f) => CpfpError::InsufficientConfirmedFunds {
            needed: f.needed,
            available: f.available,
        },
        CpfpInternalError::NoFeeAnchor(txid) => CpfpError::NoFeeAnchor(txid),
        CpfpInternalError::Create(e) => CpfpError::CreateError(e.to_string()),
        CpfpInternalError::Extract(e) => CpfpError::FinalizeError(e.to_string()),
        CpfpInternalError::FinalizeError(s) => CpfpError::FinalizeError(s),
        CpfpInternalError::Signer(e) => CpfpError::SigningError(e.to_string()),
        other => CpfpError::InternalError(other.to_string()),
    }
}

#[async_trait::async_trait]
impl OnchainWalletTrait for OzarkOnchain {
    async fn balance(&self) -> Amount {
        self.wallet.lock().await.balance().total()
    }

    async fn address(&mut self) -> anyhow::Result<Address> {
        let addr = {
            let mut w = self.wallet.lock().await;
            w.reveal_next_address(KeychainKind::External).address
        };
        self.persist().await?;
        Ok(addr)
    }

    async fn sync(&mut self, _chain: &ChainSource) -> anyhow::Result<()> {
        match &self.sync {
            OnchainSync::Esplora => sync_wallet(&self.wallet, &self.db_path)
                .await
                .map_err(|e| anyhow::anyhow!(e.to_string())),
            OnchainSync::Bitcoind(rpc) => self.sync_bitcoind(rpc).await,
        }
    }

    async fn is_mine(&self, spk: &Script) -> anyhow::Result<bool> {
        Ok(self.wallet.lock().await.is_mine(spk.to_owned()))
    }

    async fn register_tx(&mut self, tx: &Transaction) -> anyhow::Result<()> {
        self.wallet
            .lock()
            .await
            .apply_unconfirmed_txs([(tx.clone(), now_secs())]);
        self.persist().await
    }

    async fn evict_tx(&mut self, txid: Txid) -> anyhow::Result<()> {
        self.wallet
            .lock()
            .await
            .apply_evicted_txs([(txid, now_secs())]);
        self.persist().await
    }

    async fn prepare_tx(
        &mut self,
        destinations: &[(Address, Amount)],
        fee_rate: FeeRate,
    ) -> anyhow::Result<Psbt> {
        let mut w = self.wallet.lock().await;
        let mut b = w.build_tx();
        b.ordering(TxOrdering::Untouched);
        for (dest, amount) in destinations {
            b.add_recipient(dest.script_pubkey(), *amount);
        }
        b.fee_rate(fee_rate);
        b.finish().context("error building tx")
    }

    async fn prepare_drain_tx(
        &mut self,
        destination: Address,
        fee_rate: FeeRate,
    ) -> anyhow::Result<Psbt> {
        let mut w = self.wallet.lock().await;
        let mut b = w.build_tx();
        b.drain_to(destination.script_pubkey());
        b.fee_rate(fee_rate);
        b.drain_wallet();
        b.finish().context("error building tx")
    }

    async fn sign_psbt(&mut self, mut psbt: Psbt) -> anyhow::Result<Psbt> {
        let w = self.wallet.lock().await;
        let finalized = w
            .sign_with_signers(&mut psbt, &[&self.signers], Self::sign_opts())
            .context("signing error")?;
        anyhow::ensure!(finalized, "failed to sign the transaction");
        Ok(psbt)
    }

    async fn finish_psbt(&mut self, mut psbt: Psbt) -> anyhow::Result<Psbt> {
        {
            let mut w = self.wallet.lock().await;
            let finalized = w
                .sign_with_signers(&mut psbt, &[&self.signers], Self::sign_opts())
                .context("signing error")?;
            anyhow::ensure!(finalized, "failed to sign the transaction");
            let tx = psbt.clone().extract_tx()?;
            w.apply_unconfirmed_txs([(tx, now_secs())]);
        }
        self.persist().await?;
        Ok(psbt)
    }

    async fn make_signed_p2a_cpfp(
        &mut self,
        tx: &Transaction,
        fees: MakeCpfpFees,
    ) -> Result<Transaction, CpfpError> {
        let mut w = self.wallet.lock().await;
        let inner: &mut bdk_wallet::Wallet = &mut w;
        WalletExt::make_signed_p2a_cpfp(inner, tx, fees, &self.signers).map_err(|e| {
            log::error!("exit CPFP: {e}");
            cpfp_error(e)
        })
    }

    async fn store_signed_p2a_cpfp(&mut self, tx: &Transaction) -> anyhow::Result<(), CpfpError> {
        self.wallet
            .lock()
            .await
            .apply_unconfirmed_txs([(tx.clone(), now_secs())]);
        self.persist()
            .await
            .map_err(|e| CpfpError::StoreError(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bdk_wallet::bitcoin::hashes::Hash;
    use bdk_wallet::chain::{BlockId, ConfirmationBlockTime};
    use bitcoin::{transaction, BlockHash, OutPoint, ScriptBuf, Sequence, TxIn, TxOut, Witness};

    const MNEMONIC: &str =
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "ozark-bridge-{tag}-{}-{}",
            std::process::id(),
            now_secs()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d.join("onchain.db")
    }

    /// Give the wallet one confirmed output on `keychain` of `sats`.
    fn fund(w: &mut bdk_wallet::Wallet, keychain: KeychainKind, sats: u64, height: u32) {
        let spk = w.reveal_next_address(keychain).address.script_pubkey();
        let tx = Transaction {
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
        let mut cp = w.latest_checkpoint();
        cp = cp.insert(block);
        let mut update = bdk_wallet::Update::default();
        update.chain = Some(cp);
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

    /// A zero-fee v3 parent with a P2A anchor, like a Bark exit transaction.
    fn exit_parent() -> Transaction {
        Transaction {
            version: transaction::Version(3),
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(Txid::from_byte_array([7; 32]), 0),
                script_sig: ScriptBuf::new(),
                sequence: Sequence::MAX,
                witness: Witness::new(),
            }],
            output: vec![
                TxOut {
                    value: Amount::from_sat(50_000),
                    script_pubkey: ScriptBuf::from_bytes(vec![0x51]),
                },
                bitcoin_ext::fee::fee_anchor(),
            ],
        }
    }

    fn bridge(tag: &str) -> (OzarkOnchain, SharedWallet) {
        let path = tmp(tag);
        let w = crate::onchain::create_wallet(MNEMONIC, None, Network::Regtest, &path).unwrap();
        let shared: SharedWallet = Arc::new(tokio::sync::Mutex::new(w));
        let b = OzarkOnchain::new(
            shared.clone(),
            path,
            MNEMONIC,
            Network::Regtest,
            OnchainSync::Esplora,
        )
        .unwrap();
        (b, shared)
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// The CPFP child spends the parent's anchor plus a confirmed UTXO of the
    /// OZark wallet, is fully signed, and pays the package fee asked for.
    #[test]
    fn cpfp_spends_anchor_and_pays_package_fee() {
        let (mut b, shared) = bridge("cpfp");
        rt().block_on(async {
            fund(
                &mut *shared.lock().await,
                KeychainKind::External,
                100_000,
                10,
            );
            let parent = exit_parent();
            let rate = FeeRate::from_sat_per_vb(5).unwrap();
            let child = b
                .make_signed_p2a_cpfp(&parent, MakeCpfpFees::Effective(rate))
                .await
                .expect("cpfp");
            let anchor = OutPoint::new(parent.compute_txid(), 1);
            assert!(child.input.iter().any(|i| i.previous_output == anchor));
            assert!(child
                .input
                .iter()
                .all(|i| i.previous_output == anchor || !i.witness.is_empty()));
            let input_value = Amount::from_sat(100_000);
            let out: Amount = child.output.iter().map(|o| o.value).sum();
            let fee = input_value - out;
            let package_weight = parent.weight() + child.weight();
            assert!(fee >= rate * package_weight, "fee {fee} below package rate");
            b.store_signed_p2a_cpfp(&child).await.unwrap();
        });
    }

    /// Change outputs (internal keychain) are signable too.
    #[test]
    fn cpfp_can_spend_change_output() {
        let (mut b, shared) = bridge("change");
        rt().block_on(async {
            fund(
                &mut *shared.lock().await,
                KeychainKind::Internal,
                80_000,
                10,
            );
            let child = b
                .make_signed_p2a_cpfp(
                    &exit_parent(),
                    MakeCpfpFees::Effective(FeeRate::from_sat_per_vb(2).unwrap()),
                )
                .await
                .expect("cpfp from change output");
            assert_eq!(child.input.len(), 2);
        });
    }

    /// Without confirmed funds Bark gets the error it skips on, not a panic.
    #[test]
    fn cpfp_without_funds_reports_insufficient_funds() {
        let (mut b, _shared) = bridge("empty");
        let err = rt()
            .block_on(b.make_signed_p2a_cpfp(
                &exit_parent(),
                MakeCpfpFees::Effective(FeeRate::from_sat_per_vb(2).unwrap()),
            ))
            .unwrap_err();
        assert!(
            matches!(err, CpfpError::InsufficientConfirmedFunds { .. }),
            "{err:?}"
        );
    }
}
