use std::path::PathBuf;
use std::sync::Arc;

use bark::lightning_invoice::Bolt11Invoice;
use bark::lock_manager::memory::MemoryLockManager;
use bark::persist::sqlite::SqliteClient;
use bark::persist::BarkPersister;
use bark::{Config, OpenWalletArgs, Wallet as BarkWallet, WalletSeed};
use bitcoin::{Amount, Network};
use tokio::sync::{mpsc, oneshot};

use crate::ark::arkade_address::encode_arkade_address;
use crate::ark::config::ArkConfig;
use crate::ark::db_guard;
use crate::ark::gauge;
use crate::ark::maintenance;
use crate::ark::onchain_bridge::{OnchainSync, OzarkOnchain};
use crate::onchain::SharedWallet;
use crate::wallet::seed::validate_mnemonic;

#[derive(Debug)]
enum Request {
    NewAddress {
        respond: oneshot::Sender<Result<String, String>>,
    },
    NewArkadeAddress {
        respond: oneshot::Sender<Result<String, String>>,
    },
    Sync {
        respond: oneshot::Sender<Result<(), String>>,
    },
    Balance {
        respond: oneshot::Sender<Result<u64, String>>,
    },
    BalanceDetails {
        respond: oneshot::Sender<Result<ArkBalanceDetails, String>>,
    },
    ChainInfo {
        respond: oneshot::Sender<Result<ChainInfo, String>>,
    },
    EstimateSendFee {
        kind: SendKind,
        amount_sats: u64,
        respond: oneshot::Sender<Result<SendFeeEstimate, String>>,
    },
    PayLightningInvoice {
        invoice: String,
        amount_sats: Option<u64>,
        respond: oneshot::Sender<Result<String, String>>,
    },
    CreateBolt11Invoice {
        amount_sats: u64,
        description: Option<String>,
        respond: oneshot::Sender<Result<String, String>>,
    },
    ClaimLightningReceives {
        respond: oneshot::Sender<Result<(), String>>,
    },
    SendArkPayment {
        address: String,
        amount_sats: u64,
        respond: oneshot::Sender<Result<String, String>>,
    },
    BoardFundingAddress {
        respond: oneshot::Sender<Result<String, String>>,
    },
    History {
        respond: oneshot::Sender<Result<Vec<ArkMovementSummary>, String>>,
    },
    ListVtxos {
        respond: oneshot::Sender<Result<Vec<VtxoSummary>, String>>,
    },
    RefreshVtxos {
        respond: oneshot::Sender<Result<String, String>>,
    },
    OffboardAll {
        address: String,
        respond: oneshot::Sender<Result<String, String>>,
    },
    SendOnchain {
        address: String,
        amount_sats: u64,
        respond: oneshot::Sender<Result<String, String>>,
    },
    EstimateExit {
        respond: oneshot::Sender<Result<ExitCostEstimate, String>>,
    },
    Sovereignty {
        respond: oneshot::Sender<Result<gauge::SovereigntyReport, String>>,
    },
    ExitDrill {
        vtxo_ids: Option<Vec<String>>,
        respond: oneshot::Sender<Result<Vec<gauge::DrillResult>, String>>,
    },
    BoardFromOnchain {
        amount_sats: u64,
        respond: oneshot::Sender<Result<String, String>>,
    },
    StartExit {
        respond: oneshot::Sender<Result<(), String>>,
    },
    SyncExits {
        respond: oneshot::Sender<Result<(), String>>,
    },
    ExitStatus {
        respond: oneshot::Sender<Result<ExitStatusSummary, String>>,
    },
    DrainExits {
        address: String,
        respond: oneshot::Sender<Result<String, String>>,
    },
}

/// Serializable summary of a single exit VTXO.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ExitVtxoSummary {
    pub vtxo_id: String,
    pub amount_sats: u64,
    pub state: String,
    pub claimable: bool,
    pub pending: bool,
}

/// Serializable summary of a single spendable VTXO with its expiry height, so the
/// UI can warn before a VTXO expires (Ark VTXOs must be refreshed before expiry,
/// otherwise the funds require a unilateral on-chain exit).
#[derive(Debug, Clone, serde::Serialize)]
pub struct VtxoSummary {
    pub vtxo_id: String,
    pub amount_sats: u64,
    pub expiry_height: u32,
}

/// Serializable summary of a single Ark movement.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ArkMovementSummary {
    pub id: u32,
    pub subsystem: String,
    pub kind: String,
    pub status: String,
    pub amount_sats: i64,
    pub fee_sats: u64,
    pub created_at: i64,
    pub completed_at: Option<i64>,
    pub description: String,
}

/// Serializable summary of the current exit state.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ExitStatusSummary {
    pub has_pending: bool,
    pub pending_sats: Option<u64>,
    pub total_sats: u64,
    pub claimable_sats: u64,
    pub exits: Vec<ExitVtxoSummary>,
    /// Exit transactions waiting for a CPFP child (fee) before broadcast.
    /// Non-zero for long means the on-chain wallet lacks confirmed funds.
    pub awaiting_cpfp: usize,
    /// Confirmed balance of the on-chain wallet, which pays the exit fees.
    pub onchain_confirmed_sats: u64,
    /// Block height at which every tracked exit becomes claimable, if known.
    pub claimable_at_height: Option<u32>,
}

/// Chain tip and fee rates from Bark's chain source, i.e. the Esplora or
/// bitcoind configured for the wallet's network. Replaces the UI's direct
/// call to mainnet mempool.space, which ignored the network and Tor.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ChainInfo {
    pub network: String,
    pub tip_height: Option<u32>,
    /// Set when the tip could not be read (the fee rates may then be
    /// Bark's fallback rate).
    pub tip_error: Option<String>,
    pub fee_fast_sat_vb: u64,
    pub fee_regular_sat_vb: u64,
    pub fee_slow_sat_vb: u64,
}

/// Kind of Ark-side send whose server fee is estimated before confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SendKind {
    Lightning,
    Ark,
}

/// Server fee Bark expects for a send of `amount_sats` (shown in the
/// confirmation before paying).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SendFeeEstimate {
    pub amount_sats: u64,
    pub fee_sats: u64,
    pub total_sats: u64,
}

/// Round a fee rate up to whole sat/vB, never below 1 (relay minimum).
pub fn sat_per_vb(rate: bitcoin::FeeRate) -> u64 {
    rate.to_sat_per_vb_ceil().max(1)
}

impl ChainInfo {
    pub fn new(
        network: Network,
        tip: Result<u32, String>,
        fast: bitcoin::FeeRate,
        regular: bitcoin::FeeRate,
        slow: bitcoin::FeeRate,
    ) -> Self {
        let (tip_height, tip_error) = match tip {
            Ok(h) => (Some(h), None),
            Err(e) => (None, Some(e)),
        };
        Self {
            network: network.to_string(),
            tip_height,
            tip_error,
            fee_fast_sat_vb: sat_per_vb(fast),
            fee_regular_sat_vb: sat_per_vb(regular),
            fee_slow_sat_vb: sat_per_vb(slow),
        }
    }
}

/// Ark balance as Bark accounts for it (`Wallet::balance`), including funds
/// held by operations in progress, which the old spendable-only sum hid.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ArkBalanceDetails {
    /// Can be spent now (arkoor, Lightning, offboard, round).
    pub spendable_sats: u64,
    /// Expired or too deep for arkoor: still yours, refreshed by maintenance.
    pub needs_refresh_sats: u64,
    pub pending_in_round_sats: u64,
    pub pending_lightning_send_sats: u64,
    pub claimable_lightning_receive_sats: u64,
    pub pending_arkoor_send_sats: u64,
    pub pending_board_sats: u64,
    pub pending_offboard_sats: u64,
    pub pending_exit_sats: u64,
    /// Sum of the pending_* fields.
    pub pending_sats: u64,
    /// Everything that belongs to the Ark wallet.
    pub total_sats: u64,
}

impl From<&bark::Balance> for ArkBalanceDetails {
    fn from(b: &bark::Balance) -> Self {
        Self {
            spendable_sats: b.spendable.to_sat(),
            needs_refresh_sats: b.needs_refresh.to_sat(),
            pending_in_round_sats: b.pending_in_round.to_sat(),
            pending_lightning_send_sats: b.pending_lightning_send.to_sat(),
            claimable_lightning_receive_sats: b.claimable_lightning_receive.to_sat(),
            pending_arkoor_send_sats: b.pending_arkoor_send.to_sat(),
            pending_board_sats: b.pending_board.to_sat(),
            pending_offboard_sats: b.pending_offboard.to_sat(),
            pending_exit_sats: b.pending_exit.to_sat(),
            pending_sats: b.pending().to_sat(),
            total_sats: b.total().to_sat(),
        }
    }
}

/// Estimated on-chain cost of a unilateral exit of the whole Ark balance,
/// from Bark's `Exit::estimate_emergency_exit_fee`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ExitCostEstimate {
    pub vtxo_count: usize,
    /// Sum of the VTXOs that would be exited.
    pub exit_amount_sats: u64,
    /// Fees to broadcast the exit transactions (CPFP), paid up front from the
    /// confirmed on-chain balance. Includes Bark's safety margin.
    pub broadcast_fee_sats: u64,
    /// Fee of the final claim transaction, deducted from the exited amount.
    pub claim_fee_sats: u64,
    pub total_fee_sats: u64,
    /// What reaches the on-chain wallet in the end: exited amount minus both fees.
    pub net_recovered_sats: i64,
    pub txs_to_broadcast: usize,
    /// Fee rate used for the broadcast leg, rounded up to sat/vB.
    pub fee_rate_sat_vb: u64,
    pub onchain_confirmed_sats: u64,
    /// Confirmed on-chain sats still missing to pay the broadcast fees.
    pub onchain_shortfall_sats: u64,
    /// Bark's own total (broadcast + claim), kept for comparison.
    pub bark_total_fee_sats: u64,
    /// OZark's total from measured transaction sizes, if computed.
    pub ozark_total_fee_sats: Option<u64>,
}

impl ExitCostEstimate {
    /// Never show less than OZark's own pricing: Bark's estimate has been seen
    /// ~7x below the real cost on regtest (see `ark::gauge`).
    pub fn at_least(mut self, local_broadcast: u64, local_claim: u64) -> Self {
        self.ozark_total_fee_sats = Some(local_broadcast.saturating_add(local_claim));
        self.broadcast_fee_sats = self.broadcast_fee_sats.max(local_broadcast);
        self.claim_fee_sats = self.claim_fee_sats.max(local_claim);
        self.total_fee_sats = self.broadcast_fee_sats.saturating_add(self.claim_fee_sats);
        self.net_recovered_sats = (self.exit_amount_sats as i128 - self.total_fee_sats as i128)
            .clamp(i64::MIN as i128, i64::MAX as i128) as i64;
        self.onchain_shortfall_sats = self
            .broadcast_fee_sats
            .saturating_sub(self.onchain_confirmed_sats);
        self
    }

    pub fn assess(
        vtxo_count: usize,
        exit_amount_sats: u64,
        broadcast_fee_sats: u64,
        claim_fee_sats: u64,
        txs_to_broadcast: usize,
        fee_rate_sat_vb: u64,
        onchain_confirmed_sats: u64,
    ) -> Self {
        let total_fee_sats = broadcast_fee_sats.saturating_add(claim_fee_sats);
        let net_recovered_sats = (exit_amount_sats as i128 - total_fee_sats as i128)
            .clamp(i64::MIN as i128, i64::MAX as i128) as i64;
        Self {
            vtxo_count,
            exit_amount_sats,
            broadcast_fee_sats,
            claim_fee_sats,
            total_fee_sats,
            net_recovered_sats,
            txs_to_broadcast,
            fee_rate_sat_vb,
            onchain_confirmed_sats,
            onchain_shortfall_sats: broadcast_fee_sats.saturating_sub(onchain_confirmed_sats),
            bark_total_fee_sats: total_fee_sats,
            ozark_total_fee_sats: None,
        }
    }
}

/// Advance every unilateral exit as far as possible: sync the on-chain wallet
/// (to see fee funds and confirmations), then let Bark build and broadcast the
/// CPFP children with OZark's on-chain wallet and move each exit forward.
pub(crate) async fn progress_exits(wallet: &BarkWallet) -> Result<(), String> {
    if let Err(e) = wallet.sync_onchain().await {
        log::warn!("on-chain sync before exit progress failed: {e:#}");
    }
    wallet
        .exit_mgr()
        .progress_exits_with_cpfp(wallet, None)
        .await
        .map_err(|e| format!("{e:#}"))?;
    Ok(())
}

async fn confirmed_onchain_sats(onchain: &SharedWallet) -> u64 {
    onchain.lock().await.balance().confirmed.to_sat()
}

/// Origin of a VTXO for the gauge (spec-jauge.md §1.1): no arkoor transition =
/// round or board; all transition keys ours = own change; otherwise received
/// out of round (depends on the sender until refreshed).
async fn vtxo_origin(wallet: &BarkWallet, id: bark::ark::VtxoId) -> maille_gauge::VtxoOrigin {
    use maille_gauge::VtxoOrigin;
    let full = match wallet.get_full_vtxo(id).await {
        Ok(f) => f,
        Err(_) => return VtxoOrigin::Unknown,
    };
    let transitions = full.past_arkoor_pubkeys();
    if transitions.is_empty() {
        return VtxoOrigin::Round;
    }
    for keys in &transitions {
        for pk in keys {
            match wallet.pubkey_keypair(pk).await {
                Ok(Some(_)) => {}
                Ok(None) => return VtxoOrigin::OutOfRound,
                Err(_) => return VtxoOrigin::Unknown,
            }
        }
    }
    VtxoOrigin::OwnOutOfRound
}

/// Tip and gauge fee rates from Bark's chain source (refreshed first).
async fn gauge_chain_context(wallet: &BarkWallet) -> Result<maille_gauge::ChainContext, String> {
    let chain = wallet.chain();
    if let Err(e) = chain
        .update_fee_rates(wallet.config().fallback_fee_rate)
        .await
    {
        log::warn!("fee rate update failed: {e:#}");
    }
    let tip = chain
        .tip()
        .await
        .map_err(|e| format!("chain tip unavailable: {e:#}"))?
        .to_u32();
    let rates = chain.fee_rates().await;
    Ok(gauge::chain_context(tip, rates.fast, rates.regular))
}

/// Gauge inputs for every live VTXO not already in an exit.
async fn gauge_inputs(
    wallet: &BarkWallet,
) -> Result<(Vec<maille_gauge::VtxoInput>, Vec<bark::ark::VtxoId>, usize), String> {
    let mut inputs = Vec::new();
    let mut ids = Vec::new();
    let mut exiting = 0;
    for v in wallet.vtxos().await.map_err(|e| format!("{e:#}"))? {
        if wallet.exit_mgr().is_exiting(v.id()).await {
            exiting += 1;
            continue;
        }
        inputs.push(maille_gauge::VtxoInput {
            id: v.id().to_string(),
            amount_sats: v.amount().to_sat(),
            expiry_height: v.expiry_height().to_u32(),
            exit_depth: v.exit_depth,
            exit_tx_weight_wu: Some(v.exit_tx_weight.to_wu()),
            unconfirmed_exit_txs: None,
            origin: vtxo_origin(wallet, v.id()).await,
        });
        ids.push(v.id());
    }
    Ok((inputs, ids, exiting))
}

/// Bark's (broadcast, claim) estimate for `ids`, in sats.
async fn bark_exit_estimate(
    wallet: &BarkWallet,
    ids: &[bark::ark::VtxoId],
) -> Result<(u64, u64), String> {
    if ids.is_empty() {
        return Ok((0, 0));
    }
    let est = wallet
        .exit_mgr()
        .estimate_emergency_exit_fee(ids, wallet, None, None, None)
        .await
        .map_err(|e| format!("{e:#}"))?;
    Ok((est.exit_broadcast_fee.to_sat(), est.claim_fee.to_sat()))
}

async fn sovereignty_report(
    wallet: &BarkWallet,
    onchain: &SharedWallet,
) -> Result<gauge::SovereigntyReport, String> {
    let ctx = gauge_chain_context(wallet).await?;
    let (inputs, ids, exiting) = gauge_inputs(wallet).await?;
    let g =
        maille_gauge::assess_wallet(&inputs, &ctx, &gauge::params()).map_err(|e| e.to_string())?;
    let wallet_exit = gauge::compare(&g.batched_exit_cost, bark_exit_estimate(wallet, &ids).await);
    Ok(gauge::SovereigntyReport {
        tip_height: ctx.tip_height,
        broadcast_feerate_sat_vb: gauge::sat_vb(ctx.broadcast_feerate),
        claim_feerate_sat_vb: gauge::sat_vb(ctx.claim_feerate),
        wallet_exit_floor_sats: gauge::floor_for(wallet_exit.shown_total_sats),
        wallet_exit,
        onchain_confirmed_sats: confirmed_onchain_sats(onchain).await,
        vtxos_already_exiting: exiting,
        gauge: g,
    })
}

/// Dry-run exit: rebuild and check each VTXO's pre-signed exit chain and price
/// it. Read-only: nothing is signed, broadcast or presigned (presigning would
/// reveal change addresses). The only network reads are the anchor lookup and
/// the exit-status sync.
async fn exit_drill(
    wallet: &BarkWallet,
    onchain: &SharedWallet,
    vtxo_ids: Option<Vec<String>>,
) -> Result<Vec<gauge::DrillResult>, String> {
    use bitcoin_ext::TransactionExt;
    use maille_gauge::drill::{evaluate_drill, AnchorCheck, DrillFacts};

    if let Err(e) = wallet.sync_exits().await {
        log::warn!("exit sync before drill failed: {e:#}");
    }
    let ctx = gauge_chain_context(wallet).await?;
    let params = gauge::params();
    let onchain_confirmed = confirmed_onchain_sats(onchain).await;
    let (inputs, ids, _) = gauge_inputs(wallet).await?;
    let wanted: Option<Vec<bark::ark::VtxoId>> = match vtxo_ids {
        Some(list) => Some(
            list.iter()
                .map(|s| {
                    s.parse::<bark::ark::VtxoId>()
                        .map_err(|_| format!("invalid VTXO id: {s}"))
                })
                .collect::<Result<_, _>>()?,
        ),
        None => None,
    };
    let ran_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let mut out = Vec::new();
    for (input, id) in inputs.iter().zip(&ids) {
        if wanted.as_ref().is_some_and(|w| !w.contains(id)) {
            continue;
        }
        let mut facts = DrillFacts {
            vtxo_id: input.id.clone(),
            amount_sats: input.amount_sats,
            expiry_height: input.expiry_height,
            origin: input.origin,
            exit_depth: input.exit_depth,
            chain_tx_weights_wu: Vec::new(),
            confirmed_txs: None,
            has_all_witnesses: false,
            is_standard: false,
            all_txs_have_fee_anchor: None,
            anchor_check: AnchorCheck::NotRun("VTXO not loaded".into()),
            onchain_confirmed_sats: Some(onchain_confirmed),
        };
        match wallet.get_full_vtxo(*id).await {
            Ok(full) => {
                let txs: Vec<_> = full.transactions().collect();
                facts.chain_tx_weights_wu = txs.iter().map(|i| i.tx.weight().to_wu()).collect();
                facts.all_txs_have_fee_anchor =
                    Some(txs.iter().all(|i| i.tx.fee_anchor().is_some()));
                facts.has_all_witnesses = full.has_all_witnesses();
                facts.is_standard = full.check_standard().is_ok();
                facts.anchor_check = match wallet.validate_vtxo(&full).await {
                    Ok(()) => AnchorCheck::Valid,
                    Err(bark::vtxo::VtxoValidationError::AnchorNotFound) => {
                        AnchorCheck::AnchorNotFound
                    }
                    Err(bark::vtxo::VtxoValidationError::Chain(e)) => {
                        AnchorCheck::NotRun(format!("{e:#}"))
                    }
                    Err(e) => AnchorCheck::Invalid(e.to_string()),
                };
                if let Ok(rem) = wallet.remaining_exit_transactions(&[*id]).await {
                    if let Some(unconfirmed) = rem.exits.get(id) {
                        let total = facts.chain_tx_weights_wu.len();
                        facts.confirmed_txs =
                            u16::try_from(total.saturating_sub(unconfirmed.len())).ok();
                    }
                }
            }
            Err(e) => facts.anchor_check = AnchorCheck::NotRun(format!("{e:#}")),
        }
        let report = evaluate_drill(&facts, &ctx, &params).map_err(|e| e.to_string())?;
        let cost = gauge::compare(
            &report.assessment.cost,
            bark_exit_estimate(wallet, &[*id]).await,
        );
        out.push(gauge::DrillResult {
            report,
            cost,
            tip_height: ctx.tip_height,
            ran_at,
            nothing_broadcast: true,
        });
    }
    Ok(out)
}

/// Handle to an Ark wallet running on a dedicated single-threaded runtime.
#[derive(Clone)]
pub struct ArkService {
    tx: mpsc::UnboundedSender<Request>,
    maintenance: maintenance::SharedStatus,
}

impl ArkService {
    /// Start a dedicated thread that owns the Bark wallet.
    /// The wallet is created inside the thread so it never needs to cross thread boundaries.
    pub async fn start(
        mnemonic: String,
        network: Network,
        db_path: PathBuf,
        ark_config: ArkConfig,
        onchain: SharedWallet,
        onchain_db_path: PathBuf,
    ) -> Result<Self, String> {
        let (tx, mut rx) = mpsc::unbounded_channel::<Request>();
        let (init_tx, init_rx) = oneshot::channel::<Result<(), String>>();

        let onchain_for_bark = onchain.clone();
        let maintenance: maintenance::SharedStatus = Default::default();
        let maintenance_status = maintenance.clone();
        std::thread::spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = init_tx.send(Err(format!("runtime build failed: {e}")));
                    return;
                }
            };

            rt.block_on(async {
                let wallet = async {
                    let mnemonic = validate_mnemonic(&mnemonic)
                        .map_err(|e| format!("invalid mnemonic: {e}"))?;

                    let mut config = Config::network_default(network);
                    config.server_address = ark_config.server_address;
                    config.esplora_address = ark_config.esplora_address;
                    let mut onchain_sync = OnchainSync::Esplora;
                    if let (None, Some(b)) = (&config.esplora_address, &ark_config.bitcoind) {
                        let auth = b.auth()?;
                        onchain_sync = OnchainSync::bitcoind(&b.address, auth)?;
                        config.bitcoind_address = Some(b.address.clone());
                        config.bitcoind_cookiefile = b.cookiefile.as_ref().map(PathBuf::from);
                        config.bitcoind_user = b.user.clone();
                        config.bitcoind_pass = b.pass.clone().map(Into::into);
                    }
                    // OZark's own BDK wallet pays exit fees (CPFP) and funds boards.
                    let bridge = OzarkOnchain::new(
                        onchain_for_bark,
                        onchain_db_path,
                        &mnemonic.to_string(),
                        network,
                        onchain_sync,
                    )?;
                    let bridge: Arc<tokio::sync::RwLock<dyn bark::onchain::OnchainWalletTrait>> =
                        Arc::new(tokio::sync::RwLock::new(bridge));
                    #[allow(deprecated)]
                    {
                        config.server_access_token = ark_config.server_access_token;
                    }

                    // Never let Bark migrate an existing database without a
                    // backup, and never open a database from a newer schema.
                    let prepared = db_guard::prepare(&db_path)?;

                    let db: Arc<dyn BarkPersister> = Arc::new(
                        SqliteClient::open(&db_path).map_err(|e| {
                            db_guard::migration_failed_message(
                                &format!("sqlite: {e:#}"),
                                &prepared,
                            )
                        })?,
                    );

                    // Same derivation as bark-wallet 0.2 (m/350'), so existing
                    // VTXO keys are unchanged.
                    let seed = WalletSeed::new_from_seed(network, &mnemonic.to_seed(""));

                    BarkWallet::open(
                        network,
                        seed,
                        config,
                        OpenWalletArgs {
                            run_daemon: false,
                            persister: Some(db),
                            lock_manager: Some(Box::new(MemoryLockManager::new())),
                            onchain: Some(bridge),
                            create_if_not_exists: true,
                            create_without_server: false,
                            ..Default::default()
                        },
                    )
                    .await
                    .map_err(|e| {
                        db_guard::migration_failed_message(
                            &format!("ark open failed: {e:#}"),
                            &prepared,
                        )
                    })
                }
                .await;

                let wallet = match wallet {
                    Ok(w) => w,
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };

                let _ = init_tx.send(Ok(()));

                // Background maintenance on its own wallet clone: it never
                // holds the request queue's lock below.
                tokio::spawn(maintenance::run(wallet.clone(), maintenance_status));

                let wallet = tokio::sync::Mutex::new(wallet);

                while let Some(req) = rx.recv().await {
                    match req {
                        Request::NewAddress { respond } => {
                            let res = async {
                                let wallet = wallet.lock().await;
                                let addr = wallet.new_address().await.map_err(|e| e.to_string())?;
                                Ok::<_, String>(addr.to_string())
                            }
                            .await;
                            let _ = respond.send(res);
                        }
                        Request::NewArkadeAddress { respond } => {
                            let res = async {
                                let wallet = wallet.lock().await;
                                let ark_info =
                                    wallet.require_ark_info().await.map_err(|e| e.to_string())?;
                                let server_pubkey = ark_info.server_pubkey;
                                let exit_delta = ark_info.vtxo_exit_delta;

                                let (keypair, _) = wallet
                                    .derive_store_next_keypair()
                                    .await
                                    .map_err(|e| e.to_string())?;
                                let user_pubkey = keypair.public_key();

                                let policy = bark::ark::VtxoPolicy::new_pubkey(user_pubkey);
                                let pubkey_policy = match policy {
                                    bark::ark::VtxoPolicy::Pubkey(p) => p,
                                    _ => {
                                        return Err("unexpected VTXO policy variant".to_string());
                                    }
                                };
                                let taproot_info = pubkey_policy.taproot(server_pubkey, exit_delta);
                                let output_key = taproot_info.output_key().serialize();
                                let server_xonly = server_pubkey.x_only_public_key().0.serialize();
                                let testnet = ark_info.network != bitcoin::Network::Bitcoin;

                                encode_arkade_address(testnet, server_xonly, output_key)
                                    .map_err(|e| e.to_string())
                            }
                            .await;
                            let _ = respond.send(res);
                        }
                        Request::Sync { respond } => {
                            let res = async {
                                let wallet = wallet.lock().await;
                                wallet.sync().await;
                                Ok::<_, String>(())
                            }
                            .await;
                            let _ = respond.send(res);
                        }
                        Request::Balance { respond } => {
                            let res = async {
                                let wallet = wallet.lock().await;
                                let vtxos =
                                    wallet.spendable_vtxos().await.map_err(|e| e.to_string())?;
                                let sats: u64 = vtxos.iter().try_fold(0u64, |acc, v| {
                                    acc.checked_add(v.amount().to_sat())
                                        .ok_or_else(|| "ARK balance overflow".to_string())
                                })?;
                                Ok::<_, String>(sats)
                            }
                            .await;
                            let _ = respond.send(res);
                        }
                        Request::ChainInfo { respond } => {
                            let res = async {
                                let wallet = wallet.lock().await;
                                let chain = wallet.chain();
                                if let Err(e) = chain
                                    .update_fee_rates(wallet.config().fallback_fee_rate)
                                    .await
                                {
                                    log::warn!("fee rate update failed: {e:#}");
                                }
                                let tip = chain
                                    .tip()
                                    .await
                                    .map(|h| h.to_u32())
                                    .map_err(|e| format!("{e:#}"));
                                let rates = chain.fee_rates().await;
                                Ok::<_, String>(ChainInfo::new(
                                    chain.network(),
                                    tip,
                                    rates.fast,
                                    rates.regular,
                                    rates.slow,
                                ))
                            }
                            .await;
                            let _ = respond.send(res);
                        }
                        Request::EstimateSendFee {
                            kind,
                            amount_sats,
                            respond,
                        } => {
                            let res = async {
                                let wallet = wallet.lock().await;
                                if amount_sats > Amount::MAX_MONEY.to_sat() {
                                    return Err(format!("amount exceeds maximum: {amount_sats}"));
                                }
                                let amount = Amount::from_sat(amount_sats);
                                let est = match kind {
                                    SendKind::Lightning => {
                                        wallet.estimate_lightning_send_fee(amount).await
                                    }
                                    SendKind::Ark => wallet.estimate_arkoor_payment_fee(amount).await,
                                }
                                .map_err(|e| format!("{e:#}"))?;
                                Ok::<_, String>(SendFeeEstimate {
                                    amount_sats,
                                    fee_sats: est.fee.to_sat(),
                                    total_sats: amount_sats.saturating_add(est.fee.to_sat()),
                                })
                            }
                            .await;
                            let _ = respond.send(res);
                        }
                        Request::BalanceDetails { respond } => {
                            let res = async {
                                let wallet = wallet.lock().await;
                                let b = wallet.balance().await.map_err(|e| format!("{e:#}"))?;
                                Ok::<_, String>(ArkBalanceDetails::from(&b))
                            }
                            .await;
                            let _ = respond.send(res);
                        }
                        Request::PayLightningInvoice {
                            invoice,
                            amount_sats,
                            respond,
                        } => {
                            let res = async {
                                let wallet = wallet.lock().await;
                                let invoice = invoice
                                    .parse::<Bolt11Invoice>()
                                    .map_err(|e| format!("invalid invoice: {e}"))?;
                                let amount = amount_sats
                                    .map(|a| {
                                        if a > Amount::MAX_MONEY.to_sat() {
                                            Err(format!("amount exceeds maximum: {a}"))
                                        } else {
                                            Ok(Amount::from_sat(a))
                                        }
                                    })
                                    .transpose()?;

                                // Verify the spendable Ark balance covers the invoice
                                // amount before attempting payment, so the user gets a
                                // clear error instead of a confusing failure deep in bark.
                                let required_sats = match amount {
                                    Some(a) => a.to_sat(),
                                    None => invoice
                                        .amount_milli_satoshis()
                                        .map(|msat| msat / 1000)
                                        .unwrap_or(0),
                                };
                                let spendable: u64 = wallet
                                    .spendable_vtxos()
                                    .await
                                    .map_err(|e| e.to_string())?
                                    .iter()
                                    .map(|v| v.amount().to_sat())
                                    .sum();
                                if required_sats > spendable {
                                    return Err(format!(
                                        "insufficient Ark balance: {spendable} sat available, \
                                         invoice needs at least {required_sats} sat (plus routing fees)"
                                    ));
                                }

                                let paid = wallet
                                    .pay_lightning_invoice(invoice, amount, true)
                                    .await
                                    .map_err(|e| e.to_string())?;
                                Ok::<_, String>(paid.to_string())
                            }
                            .await;
                            let _ = respond.send(res);
                        }
                        Request::CreateBolt11Invoice {
                            amount_sats,
                            description,
                            respond,
                        } => {
                            let res = async {
                                let wallet = wallet.lock().await;
                                if amount_sats > Amount::MAX_MONEY.to_sat() {
                                    return Err(format!("amount exceeds maximum: {amount_sats}"));
                                }
                                let amount = Amount::from_sat(amount_sats);
                                let invoice = wallet
                                    .bolt11_invoice(amount, description, None)
                                    .await
                                    .map_err(|e| e.to_string())?;
                                Ok::<_, String>(invoice.to_string())
                            }
                            .await;
                            let _ = respond.send(res);
                        }
                        Request::ClaimLightningReceives { respond } => {
                            let res = async {
                                let wallet = wallet.lock().await;
                                wallet
                                    .try_claim_all_lightning_receives(false)
                                    .await
                                    .map_err(|e| e.to_string())?;
                                Ok::<_, String>(())
                            }
                            .await;
                            let _ = respond.send(res);
                        }
                        Request::SendArkPayment {
                            address,
                            amount_sats,
                            respond,
                        } => {
                            let res = async {
                                let wallet = wallet.lock().await;
                                let address = address
                                    .parse::<bark::ark::Address>()
                                    .map_err(|e| format!("invalid ark address: {e}"))?;
                                if amount_sats > Amount::MAX_MONEY.to_sat() {
                                    return Err(format!("amount exceeds maximum: {amount_sats}"));
                                }
                                let amount = Amount::from_sat(amount_sats);
                                let movement = wallet
                                    .send_arkoor_payment(&address, amount)
                                    .await
                                    .map_err(|e| e.to_string())?;
                                Ok::<_, String>(format!("sent (movement {})", movement.0))
                            }
                            .await;
                            let _ = respond.send(res);
                        }
                        Request::BoardFundingAddress { respond } => {
                            // bark-wallet 0.9 removed `board_funding_address`: funding a
                            // bare board address before the server has co-signed the
                            // exit transaction can lock the coins until expiry, after
                            // which the server can sweep them. Boards must now be
                            // funded from an on-chain wallet Bark can drive.
                            let res: Result<String, String> = Err(
                                "board funding addresses were removed in bark-wallet 0.9 \
                                 (funding one before the server co-signs is unsafe); \
                                 board from the on-chain wallet instead (board_onchain_command)"
                                    .to_string(),
                            );
                            let _ = respond.send(res);
                        }
                        Request::History { respond } => {
                            let res = async {
                                let wallet = wallet.lock().await;
                                let movements =
                                    wallet.history().await.map_err(|e| e.to_string())?;
                                let summaries = movements
                                    .into_iter()
                                    .map(|m| {
                                        let description = m
                                            .lightning_invoice()
                                            .map(|i| i.to_string())
                                            .or_else(|| {
                                                m.sent_to
                                                    .first()
                                                    .or_else(|| m.received_on.first())
                                                    .map(|d| format!("{:?}", d.destination))
                                            })
                                            .unwrap_or_default();
                                        ArkMovementSummary {
                                            id: m.id.0,
                                            subsystem: m.subsystem.name,
                                            kind: m.subsystem.kind,
                                            status: m.status.to_string(),
                                            amount_sats: m.effective_balance.to_sat(),
                                            fee_sats: m.offchain_fee.to_sat(),
                                            created_at: m.time.created_at.timestamp(),
                                            completed_at: m
                                                .time
                                                .completed_at
                                                .map(|t| t.timestamp()),
                                            description,
                                        }
                                    })
                                    .collect();
                                Ok::<_, String>(summaries)
                            }
                            .await;
                            let _ = respond.send(res);
                        }
                        Request::RefreshVtxos { respond } => {
                            let res = async {
                                let wallet = wallet.lock().await;
                                let vtxos =
                                    wallet.spendable_vtxos().await.map_err(|e| e.to_string())?;
                                let status = wallet
                                    .refresh_vtxos(&vtxos)
                                    .await
                                    .map_err(|e| e.to_string())?;
                                let msg = match status {
                                    Some(s) => format!("refresh initiated: {s:?}"),
                                    None => "no vtxos needed refresh".into(),
                                };
                                Ok::<_, String>(msg)
                            }
                            .await;
                            let _ = respond.send(res);
                        }
                        Request::ListVtxos { respond } => {
                            let res = async {
                                let wallet = wallet.lock().await;
                                let vtxos = wallet
                                    .spendable_vtxos()
                                    .await
                                    .map_err(|e| e.to_string())?;
                                let summaries = vtxos
                                    .iter()
                                    .map(|v| VtxoSummary {
                                        vtxo_id: v.id().to_string(),
                                        amount_sats: v.amount().to_sat(),
                                        expiry_height: v.expiry_height().to_u32(),
                                    })
                                    .collect::<Vec<_>>();
                                Ok::<_, String>(summaries)
                            }
                            .await;
                            let _ = respond.send(res);
                        }
                        Request::OffboardAll { address, respond } => {
                            let res = async {
                                let wallet = wallet.lock().await;
                                let address = address
                                    .parse::<bitcoin::Address<_>>()
                                    .map_err(|e| format!("invalid bitcoin address: {e}"))?
                                    .require_network(network)
                                    .map_err(|e| format!("address network mismatch: {e}"))?;
                                let res = wallet
                                    .offboard_all(address)
                                    .await
                                    .map_err(|e| e.to_string())?;
                                Ok::<_, String>(res.txid.to_string())
                            }
                            .await;
                            let _ = respond.send(res);
                        }
                        Request::SendOnchain {
                            address,
                            amount_sats,
                            respond,
                        } => {
                            let res = async {
                                let wallet = wallet.lock().await;
                                let address = address
                                    .parse::<bitcoin::Address<_>>()
                                    .map_err(|e| format!("invalid bitcoin address: {e}"))?
                                    .require_network(network)
                                    .map_err(|e| format!("address network mismatch: {e}"))?;
                                if amount_sats > Amount::MAX_MONEY.to_sat() {
                                    return Err(format!("amount exceeds maximum: {amount_sats}"));
                                }
                                let amount = Amount::from_sat(amount_sats);
                                let res = wallet
                                    .send_onchain(address, amount)
                                    .await
                                    .map_err(|e| e.to_string())?;
                                Ok::<_, String>(res.txid.to_string())
                            }
                            .await;
                            let _ = respond.send(res);
                        }
                        Request::EstimateExit { respond } => {
                            let res = async {
                                let wallet = wallet.lock().await;
                                // Fresh fee rates from the chain source before pricing.
                                if let Err(e) = wallet
                                    .chain()
                                    .update_fee_rates(wallet.config().fallback_fee_rate)
                                    .await
                                {
                                    log::warn!("fee rate update failed: {e:#}");
                                }
                                // Same selection as start_exit_for_entire_wallet: unspent,
                                // standard VTXOs not already exiting.
                                let mut ids = Vec::new();
                                let mut amount: u64 = 0;
                                for v in wallet.vtxos().await.map_err(|e| e.to_string())? {
                                    if wallet.exit_mgr().is_exiting(v.id()).await {
                                        continue;
                                    }
                                    let standard = match wallet.get_full_vtxo(v.id()).await {
                                        Ok(full) => full.check_standard().is_ok(),
                                        Err(_) => false,
                                    };
                                    if !standard {
                                        continue;
                                    }
                                    amount = amount.saturating_add(v.amount().to_sat());
                                    ids.push(v.id());
                                }
                                if ids.is_empty() {
                                    return Err("no Ark funds to exit; nothing to do".to_string());
                                }
                                let est = wallet
                                    .exit_mgr()
                                    .estimate_emergency_exit_fee(&ids, &wallet, None, None, None)
                                    .await
                                    .map_err(|e| format!("exit fee estimate failed: {e}"))?;
                                let bark_est = ExitCostEstimate::assess(
                                    ids.len(),
                                    amount,
                                    est.exit_broadcast_fee.to_sat(),
                                    est.claim_fee.to_sat(),
                                    est.txs_to_broadcast,
                                    est.fee_rate.to_sat_per_vb_ceil(),
                                    confirmed_onchain_sats(&onchain).await,
                                );
                                // OZark's own pricing of the same VTXOs (measured sizes,
                                // relay-minimum floor); the higher figure is shown.
                                let local = match gauge_chain_context(&wallet).await {
                                    Ok(ctx) => {
                                        let (inputs, _, _) = gauge_inputs(&wallet).await?;
                                        let chosen: Vec<_> = inputs
                                            .into_iter()
                                            .filter(|i| ids.iter().any(|id| id.to_string() == i.id))
                                            .collect();
                                        Some(maille_gauge::wallet_exit_cost(
                                            &chosen,
                                            &ctx,
                                            &gauge::params(),
                                        ))
                                    }
                                    Err(e) => {
                                        log::warn!("local exit pricing unavailable: {e}");
                                        None
                                    }
                                };
                                Ok(match local {
                                    Some(l) => bark_est.at_least(l.broadcast_fee_sats, l.claim_fee_sats),
                                    None => bark_est,
                                })
                            }
                            .await;
                            let _ = respond.send(res);
                        }
                        Request::Sovereignty { respond } => {
                            let wallet = wallet.lock().await;
                            let _ = respond.send(sovereignty_report(&wallet, &onchain).await);
                        }
                        Request::ExitDrill { vtxo_ids, respond } => {
                            let wallet = wallet.lock().await;
                            let _ = respond.send(exit_drill(&wallet, &onchain, vtxo_ids).await);
                        }
                        Request::BoardFromOnchain {
                            amount_sats,
                            respond,
                        } => {
                            let res = async {
                                let wallet = wallet.lock().await;
                                if amount_sats > Amount::MAX_MONEY.to_sat() {
                                    return Err(format!("amount exceeds maximum: {amount_sats}"));
                                }
                                if let Err(e) = wallet.sync_onchain().await {
                                    log::warn!("on-chain sync before board failed: {e:#}");
                                }
                                let board = wallet
                                    .board_amount(Amount::from_sat(amount_sats))
                                    .await
                                    .map_err(|e| format!("{e:#}"))?;
                                Ok::<_, String>(board.funding_tx.compute_txid().to_string())
                            }
                            .await;
                            let _ = respond.send(res);
                        }
                        Request::StartExit { respond } => {
                            let res = async {
                                let wallet = wallet.lock().await;
                                // Don't start a unilateral exit (which spends on-chain
                                // fees) when there are no funds to exit.
                                let spendable = wallet
                                    .spendable_vtxos()
                                    .await
                                    .map_err(|e| e.to_string())?;
                                if spendable.is_empty() {
                                    return Err(
                                        "no Ark funds to exit; nothing to do".to_string()
                                    );
                                }
                                wallet
                                    .exit_mgr()
                                    .start_exit_for_entire_wallet()
                                    .await
                                    .map_err(|e| e.to_string())?;
                                // Broadcast right away: CPFP from the on-chain wallet.
                                if let Err(e) = progress_exits(&wallet).await {
                                    log::warn!("exit started but first progress failed: {e}");
                                }
                                Ok::<_, String>(())
                            }
                            .await;
                            let _ = respond.send(res);
                        }
                        Request::SyncExits { respond } => {
                            let res = async {
                                let wallet = wallet.lock().await;
                                progress_exits(&wallet).await
                            }
                            .await;
                            let _ = respond.send(res);
                        }
                        Request::ExitStatus { respond } => {
                            let res = async {
                                let wallet = wallet.lock().await;
                                let exits = wallet.exit_mgr().get_exit_vtxos().await;

                                let mut summaries = Vec::with_capacity(exits.len());
                                let mut total_sats: u64 = 0;
                                let mut claimable_sats: u64 = 0;
                                let mut pending_total: u64 = 0;
                                for exit in &exits {
                                    let sats = exit.amount().to_sat();
                                    total_sats = total_sats
                                        .checked_add(sats)
                                        .ok_or_else(|| "exit total overflow".to_string())?;
                                    if exit.is_claimable() {
                                        claimable_sats =
                                            claimable_sats.checked_add(sats).ok_or_else(|| {
                                                "claimable total overflow".to_string()
                                            })?;
                                    }
                                    if exit.state().is_pending() {
                                        pending_total = pending_total.saturating_add(sats);
                                    }
                                    summaries.push(ExitVtxoSummary {
                                        vtxo_id: exit.id().to_string(),
                                        amount_sats: sats,
                                        state: format!("{:?}", exit.state()),
                                        claimable: exit.is_claimable(),
                                        pending: exit.state().is_pending(),
                                    });
                                }

                                // `Exit::try_pending_total` was removed in bark-wallet 0.9;
                                // sum the exits that are still pending instead.
                                let pending_sats = Some(pending_total);

                                let awaiting_cpfp = wallet
                                    .exit_mgr()
                                    .exits_needing_cpfp()
                                    .await
                                    .iter()
                                    .filter(|r| r.rbf_requirement.is_none())
                                    .count();
                                Ok::<_, String>(ExitStatusSummary {
                                    has_pending: wallet.exit_mgr().has_pending_exits().await,
                                    pending_sats,
                                    total_sats,
                                    claimable_sats,
                                    exits: summaries,
                                    awaiting_cpfp,
                                    onchain_confirmed_sats: confirmed_onchain_sats(&onchain).await,
                                    claimable_at_height: wallet
                                        .exit_mgr()
                                        .all_claimable_at_height()
                                        .await
                                        .map(|h| h.to_u32()),
                                })
                            }
                            .await;
                            let _ = respond.send(res);
                        }
                        Request::DrainExits { address, respond } => {
                            let res = async {
                                let wallet = wallet.lock().await;
                                // No address given: claim to OZark's own on-chain wallet.
                                let address = if address.trim().is_empty() {
                                    let onchain = wallet
                                        .onchain()
                                        .ok_or("no on-chain wallet configured")?;
                                    let addr = onchain
                                        .write()
                                        .await
                                        .address()
                                        .await
                                        .map_err(|e| format!("{e:#}"))?;
                                    addr
                                } else {
                                    address
                                        .parse::<bitcoin::Address<_>>()
                                        .map_err(|e| format!("invalid bitcoin address: {e}"))?
                                        .require_network(network)
                                        .map_err(|e| format!("address network mismatch: {e}"))?
                                };
                                let claimable = wallet.exit_mgr().list_claimable().await;
                                if claimable.is_empty() {
                                    return Err("no claimable exits".into());
                                }
                                let mut psbt = wallet
                                    .exit_mgr()
                                    .drain_exits(&claimable, &wallet, address, None)
                                    .await
                                    .map_err(|e| e.to_string())?;
                                wallet
                                    .exit_mgr()
                                    .sign_exit_claim_inputs(&mut psbt, &wallet)
                                    .await
                                    .map_err(|e| e.to_string())?;
                                let tx =
                                    psbt.extract_tx().map_err(|e| format!("extract tx: {e}"))?;
                                let txid = tx.compute_txid();
                                wallet
                                    .chain()
                                    .broadcast_tx(&tx)
                                    .await
                                    .map_err(|e| e.to_string())?;
                                Ok::<_, String>(txid.to_string())
                            }
                            .await;
                            let _ = respond.send(res);
                        }
                    }
                }
            });
        });

        init_rx
            .await
            .map_err(|_| "ark service init cancelled")?
            .map(|_| Self { tx, maintenance })
    }

    pub async fn new_address(&self) -> Result<String, String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(Request::NewAddress { respond })
            .map_err(|_| "ark service stopped")?;
        rx.await.map_err(|_| "ark service dropped response")?
    }

    pub async fn new_arkade_address(&self) -> Result<String, String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(Request::NewArkadeAddress { respond })
            .map_err(|_| "ark service stopped")?;
        rx.await.map_err(|_| "ark service dropped response")?
    }

    pub async fn sync(&self) -> Result<(), String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(Request::Sync { respond })
            .map_err(|_| "ark service stopped")?;
        rx.await.map_err(|_| "ark service dropped response")?
    }

    pub async fn balance(&self) -> Result<u64, String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(Request::Balance { respond })
            .map_err(|_| "ark service stopped")?;
        rx.await.map_err(|_| "ark service dropped response")?
    }

    pub async fn chain_info(&self) -> Result<ChainInfo, String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(Request::ChainInfo { respond })
            .map_err(|_| "ark service stopped")?;
        rx.await.map_err(|_| "ark service dropped response")?
    }

    pub async fn balance_details(&self) -> Result<ArkBalanceDetails, String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(Request::BalanceDetails { respond })
            .map_err(|_| "ark service stopped")?;
        rx.await.map_err(|_| "ark service dropped response")?
    }

    pub async fn pay_lightning_invoice(
        &self,
        invoice: String,
        amount_sats: Option<u64>,
    ) -> Result<String, String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(Request::PayLightningInvoice {
                invoice,
                amount_sats,
                respond,
            })
            .map_err(|_| "ark service stopped")?;
        rx.await.map_err(|_| "ark service dropped response")?
    }

    pub async fn estimate_send_fee(
        &self,
        kind: SendKind,
        amount_sats: u64,
    ) -> Result<SendFeeEstimate, String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(Request::EstimateSendFee {
                kind,
                amount_sats,
                respond,
            })
            .map_err(|_| "ark service stopped")?;
        rx.await.map_err(|_| "ark service dropped response")?
    }

    pub async fn create_bolt11_invoice(
        &self,
        amount_sats: u64,
        description: Option<String>,
    ) -> Result<String, String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(Request::CreateBolt11Invoice {
                amount_sats,
                description,
                respond,
            })
            .map_err(|_| "ark service stopped")?;
        rx.await.map_err(|_| "ark service dropped response")?
    }

    pub async fn claim_lightning_receives(&self) -> Result<(), String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(Request::ClaimLightningReceives { respond })
            .map_err(|_| "ark service stopped")?;
        rx.await.map_err(|_| "ark service dropped response")?
    }

    pub async fn send_ark_payment(
        &self,
        address: String,
        amount_sats: u64,
    ) -> Result<String, String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(Request::SendArkPayment {
                address,
                amount_sats,
                respond,
            })
            .map_err(|_| "ark service stopped")?;
        rx.await.map_err(|_| "ark service dropped response")?
    }

    pub async fn board_funding_address(&self) -> Result<String, String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(Request::BoardFundingAddress { respond })
            .map_err(|_| "ark service stopped")?;
        rx.await.map_err(|_| "ark service dropped response")?
    }

    pub async fn history(&self) -> Result<Vec<ArkMovementSummary>, String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(Request::History { respond })
            .map_err(|_| "ark service stopped")?;
        rx.await.map_err(|_| "ark service dropped response")?
    }

    pub async fn list_vtxos(&self) -> Result<Vec<VtxoSummary>, String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(Request::ListVtxos { respond })
            .map_err(|_| "ark service stopped")?;
        rx.await.map_err(|_| "ark service dropped response")?
    }

    pub async fn refresh_vtxos(&self) -> Result<String, String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(Request::RefreshVtxos { respond })
            .map_err(|_| "ark service stopped")?;
        rx.await.map_err(|_| "ark service dropped response")?
    }

    pub async fn offboard_all(&self, address: String) -> Result<String, String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(Request::OffboardAll { address, respond })
            .map_err(|_| "ark service stopped")?;
        rx.await.map_err(|_| "ark service dropped response")?
    }

    pub async fn send_onchain(&self, address: String, amount_sats: u64) -> Result<String, String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(Request::SendOnchain {
                address,
                amount_sats,
                respond,
            })
            .map_err(|_| "ark service stopped")?;
        rx.await.map_err(|_| "ark service dropped response")?
    }

    /// Status of the last automatic maintenance pass.
    pub fn maintenance_status(&self) -> maintenance::MaintenanceStatus {
        self.maintenance
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    pub async fn estimate_exit(&self) -> Result<ExitCostEstimate, String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(Request::EstimateExit { respond })
            .map_err(|_| "ark service stopped")?;
        rx.await.map_err(|_| "ark service dropped response")?
    }

    pub async fn sovereignty(&self) -> Result<gauge::SovereigntyReport, String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(Request::Sovereignty { respond })
            .map_err(|_| "ark service stopped")?;
        rx.await.map_err(|_| "ark service dropped response")?
    }

    pub async fn exit_drill(
        &self,
        vtxo_ids: Option<Vec<String>>,
    ) -> Result<Vec<gauge::DrillResult>, String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(Request::ExitDrill { vtxo_ids, respond })
            .map_err(|_| "ark service stopped")?;
        rx.await.map_err(|_| "ark service dropped response")?
    }

    pub async fn board_from_onchain(&self, amount_sats: u64) -> Result<String, String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(Request::BoardFromOnchain {
                amount_sats,
                respond,
            })
            .map_err(|_| "ark service stopped")?;
        rx.await.map_err(|_| "ark service dropped response")?
    }

    pub async fn start_exit(&self) -> Result<(), String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(Request::StartExit { respond })
            .map_err(|_| "ark service stopped")?;
        rx.await.map_err(|_| "ark service dropped response")?
    }

    pub async fn sync_exits(&self) -> Result<(), String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(Request::SyncExits { respond })
            .map_err(|_| "ark service stopped")?;
        rx.await.map_err(|_| "ark service dropped response")?
    }

    pub async fn exit_status(&self) -> Result<ExitStatusSummary, String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(Request::ExitStatus { respond })
            .map_err(|_| "ark service stopped")?;
        rx.await.map_err(|_| "ark service dropped response")?
    }

    pub async fn drain_exits(&self, address: String) -> Result<String, String> {
        let (respond, rx) = oneshot::channel();
        self.tx
            .send(Request::DrainExits { address, respond })
            .map_err(|_| "ark service stopped")?;
        rx.await.map_err(|_| "ark service dropped response")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sat(n: u64) -> Amount {
        Amount::from_sat(n)
    }

    #[test]
    fn chain_info_rounds_fee_rates_up() {
        let r = |kwu| bitcoin::FeeRate::from_sat_per_kwu(kwu);
        // 2.5 sat/vB -> 3 ; 0 -> 1 (relay floor) ; 20 sat/vB exact.
        let c = ChainInfo::new(Network::Signet, Ok(812_345), r(5_000), r(625), r(0));
        assert_eq!(c.network, "signet");
        assert_eq!(c.tip_height, Some(812_345));
        assert_eq!(
            (c.fee_fast_sat_vb, c.fee_regular_sat_vb, c.fee_slow_sat_vb),
            (20, 3, 1)
        );
        let c = ChainInfo::new(Network::Regtest, Err("down".into()), r(250), r(250), r(250));
        assert_eq!(c.tip_height, None);
        assert_eq!(c.tip_error.as_deref(), Some("down"));
    }

    #[test]
    fn balance_details_count_pending_funds() {
        let b = bark::Balance {
            spendable: sat(10_000),
            needs_refresh: sat(2_000),
            pending_lightning_send: sat(300),
            claimable_lightning_receive: sat(400),
            pending_in_round: sat(5_000),
            pending_exit: sat(7_000),
            pending_board: sat(20_000),
            pending_arkoor_send: sat(600),
            pending_offboard: sat(800),
        };
        let d = ArkBalanceDetails::from(&b);
        assert_eq!(d.spendable_sats, 10_000);
        assert_eq!(
            d.pending_sats,
            300 + 400 + 5_000 + 7_000 + 20_000 + 600 + 800
        );
        assert_eq!(d.total_sats, 10_000 + 2_000 + d.pending_sats);
        // The old OZark balance (spendable only) missed all of this:
        assert!(d.total_sats > d.spendable_sats + d.needs_refresh_sats);
    }

    #[test]
    fn exit_estimate_with_enough_onchain_funds() {
        let e = ExitCostEstimate::assess(2, 100_000, 3_000, 700, 4, 5, 50_000);
        assert_eq!(e.total_fee_sats, 3_700);
        assert_eq!(e.net_recovered_sats, 96_300);
        assert_eq!(e.onchain_shortfall_sats, 0);
    }

    #[test]
    fn exit_estimate_reports_shortfall_and_loss() {
        // Small balance, high fees: the exit costs more than it recovers and
        // the on-chain wallet cannot pay the broadcast fees yet.
        let e = ExitCostEstimate::assess(1, 2_000, 4_500, 600, 3, 40, 1_000);
        assert_eq!(e.onchain_shortfall_sats, 3_500);
        assert_eq!(e.net_recovered_sats, -3_100);
    }

    #[test]
    fn exit_estimate_never_overflows() {
        let e = ExitCostEstimate::assess(1, u64::MAX, u64::MAX, u64::MAX, 1, 1, 0);
        assert_eq!(e.total_fee_sats, u64::MAX);
        assert_eq!(e.net_recovered_sats, 0);
        assert_eq!(e.onchain_shortfall_sats, u64::MAX);
    }
}
