//! End-to-end check of the Ark service against a real regtest Ark server
//! (captaind) and bitcoind. Ignored by default; run with:
//!
//! ```text
//! OZARK_E2E_ASP=http://127.0.0.1:4535 OZARK_E2E_BITCOIND=http://127.0.0.1:28443 \
//! OZARK_E2E_RPC_USER=... OZARK_E2E_RPC_PASS=... OZARK_E2E_MINER_WALLET=pod \
//! cargo test --lib regtest_e2e -- --ignored --nocapture
//! ```
//!
//! It walks the paths changed for bark-wallet 0.9: open a fresh wallet, board
//! from OZark's on-chain wallet, detailed balance, chain info from Bark's
//! chain source, automatic maintenance, exit cost estimate, unilateral exit
//! with CPFP paid by the on-chain wallet, progress until claimable, claim back
//! to the on-chain wallet. Regtest only: it refuses any other network.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bitcoin::{Address, Amount, Network};
use bitcoin_ext::rpc::{Auth, Client, RpcApi};

use crate::ark::config::{ArkConfig, BitcoindConfig};
use crate::ark::ArkService;
use crate::onchain::SharedWallet;

fn env(k: &str) -> String {
    std::env::var(k).unwrap_or_else(|_| panic!("set {k}"))
}

struct Chain {
    miner: Client,
    mine_to: Address,
}

impl Chain {
    fn mine(&self, n: u64) {
        self.miner.generate_to_address(n, &self.mine_to).unwrap();
    }
    fn height(&self) -> u64 {
        self.miner.get_block_count().unwrap()
    }
    fn send(&self, to: &Address, sats: u64) {
        self.miner
            .send_to_address(
                to,
                Amount::from_sat(sats),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
    }
}

fn step(msg: impl AsRef<str>) {
    println!("[e2e {}] {}", chrono_now(), msg.as_ref());
}

fn chrono_now() -> String {
    let s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    format!("{:02}:{:02}:{:02}", (s / 3600) % 24, (s / 60) % 60, s % 60)
}

#[test]
#[ignore]
fn regtest_e2e() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(run());
}

async fn run() {
    let asp = env("OZARK_E2E_ASP");
    let btc = env("OZARK_E2E_BITCOIND");
    let (user, pass) = (env("OZARK_E2E_RPC_USER"), env("OZARK_E2E_RPC_PASS"));
    let miner_wallet = std::env::var("OZARK_E2E_MINER_WALLET").unwrap_or_else(|_| "pod".into());

    let miner = Client::new(
        &format!("{btc}/wallet/{miner_wallet}"),
        Auth::UserPass(user.clone(), pass.clone()),
    )
    .unwrap();
    let info = miner.get_blockchain_info().unwrap();
    assert_eq!(info.chain, Network::Regtest, "regtest only");
    let mine_to = miner
        .get_new_address(None, None)
        .unwrap()
        .require_network(Network::Regtest)
        .unwrap();
    let chain = Chain { miner, mine_to };

    // Fresh OZark wallet in a temp dir.
    let dir: PathBuf = std::env::temp_dir().join(format!("ozark-e2e-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    step(format!("datadir {}", dir.display()));
    let mnemonic = crate::wallet::seed::generate_mnemonic(12)
        .unwrap()
        .to_string();
    let onchain_db = dir.join("ozark-onchain.db");
    let w = crate::onchain::create_wallet(&mnemonic, None, Network::Regtest, &onchain_db).unwrap();
    let onchain: SharedWallet = Arc::new(tokio::sync::Mutex::new(w));

    let cfg = ArkConfig {
        server_address: asp,
        esplora_address: None,
        server_access_token: None,
        network: "regtest".into(),
        bitcoind: Some(BitcoindConfig {
            address: btc,
            cookiefile: None,
            user: Some(user),
            pass: Some(pass),
        }),
    };
    let svc = ArkService::start(
        mnemonic.clone(),
        Network::Regtest,
        dir.join("ozark-wallet.db"),
        cfg,
        onchain.clone(),
        onchain_db.clone(),
    )
    .await
    .expect("ark service start (wallet created on the server)");
    step("ark service started (bark-wallet 0.9.0, new wallet)");

    // Chain info from Bark's chain source matches bitcoind.
    let ci = svc.chain_info().await.unwrap();
    step(format!(
        "chain info: {ci:?}, bitcoind height {}",
        chain.height()
    ));
    assert_eq!(ci.network, "regtest");
    assert_eq!(ci.tip_height.map(u64::from), Some(chain.height()));

    // Fund the on-chain wallet: one coin to board, one to pay exit fees.
    let addr: Address = crate::onchain::get_new_address(&onchain, &onchain_db)
        .await
        .unwrap()
        .parse::<Address<_>>()
        .unwrap()
        .require_network(Network::Regtest)
        .unwrap();
    chain.send(&addr, 300_000);
    chain.send(&addr, 200_000);
    chain.mine(2);
    step(format!(
        "funded on-chain wallet {addr} with 300k + 200k sat"
    ));

    // Board from the on-chain wallet.
    let board_txid = svc.board_from_onchain(150_000).await.expect("board");
    step(format!("board funding tx {board_txid}"));
    let mut spendable = 0;
    for _ in 0..30 {
        chain.mine(1);
        svc.sync().await.unwrap();
        let d = svc.balance_details().await.unwrap();
        step(format!("balance: {d:?}"));
        spendable = d.spendable_sats;
        if spendable > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    assert!(spendable > 0, "board never became spendable");

    let m = svc.maintenance_status();
    step(format!("maintenance status: {m:?}"));
    assert!(m.passes >= 1, "maintenance pass ran at startup");

    // Refresh the board VTXO in a round (participation over the bark 0.9
    // protocol), so the exit below goes through a round tree: several exit
    // transactions, each needing its own CPFP.
    if std::env::var("OZARK_E2E_REFRESH").as_deref() == Ok("1") {
        let svc2 = svc.clone();
        let refresh = tokio::spawn(async move { svc2.refresh_vtxos().await });
        let mut out = None;
        for _ in 0..60 {
            if refresh.is_finished() {
                out = Some(refresh.await.unwrap());
                break;
            }
            chain.mine(1);
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        let out = out.expect("refresh round did not finish within ~2 min");
        step(format!("refresh: {out:?}"));
        out.expect("refresh");
        for _ in 0..10 {
            chain.mine(1);
            svc.sync().await.unwrap();
            let d = svc.balance_details().await.unwrap();
            if d.pending_in_round_sats == 0 && d.spendable_sats > 0 {
                step(format!("balance after refresh: {d:?}"));
                break;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        let v = svc.list_vtxos().await.unwrap();
        step(format!("vtxos after refresh: {v:?}"));
    }

    // Sovereignty gauge and dry-run exit drill: nothing may be broadcast.
    let gauge = svc.sovereignty().await.expect("sovereignty");
    step(format!(
        "gauge: share {:?} bps, total {} sat, by_state {:?}, wallet exit {:?}, floor {}, feerates {}/{} sat/vB",
        gauge.gauge.sovereign_share_bps,
        gauge.gauge.total_sats,
        gauge
            .gauge
            .by_state
            .iter()
            .filter(|t| t.count > 0)
            .collect::<Vec<_>>(),
        gauge.wallet_exit,
        gauge.wallet_exit_floor_sats,
        gauge.broadcast_feerate_sat_vb,
        gauge.claim_feerate_sat_vb,
    ));
    assert_eq!(gauge.gauge.total_sats, spendable_now(&svc).await);
    let mempool_before = chain.miner.get_raw_mempool().unwrap().len();
    let onchain_pre_drill = onchain.lock().await.balance().total().to_sat();
    let drill = svc.exit_drill(None).await.expect("drill");
    for d in &drill {
        step(format!(
            "drill {}: verified={} fundable={:?} issues={:?} txs={:?} cost {:?}",
            d.report.vtxo_id,
            d.report.chain_verified,
            d.report.fundable,
            d.report.issues,
            d.report.assessment.cost,
            d.cost
        ));
    }
    assert!(!drill.is_empty());
    assert!(drill
        .iter()
        .all(|d| d.report.chain_verified && d.nothing_broadcast));
    assert_eq!(chain.miner.get_raw_mempool().unwrap().len(), mempool_before);
    assert_eq!(
        onchain.lock().await.balance().total().to_sat(),
        onchain_pre_drill
    );
    step("drill: chains verified, mempool and on-chain balance unchanged");
    let drill_shown: u64 = drill.iter().map(|d| d.cost.shown_total_sats).sum();

    // Exit cost estimate, then a real unilateral exit.
    let est = svc.estimate_exit().await.expect("estimate");
    step(format!("exit estimate: {est:?}"));
    assert!(est.broadcast_fee_sats > 0);
    assert_eq!(est.onchain_shortfall_sats, 0);

    let onchain_before = onchain.lock().await.balance().total().to_sat();
    svc.start_exit().await.expect("start exit");
    step("exit started");

    let mut claimable = 0;
    let mut last = String::new();
    for i in 0..80 {
        svc.sync_exits().await.expect("progress exits");
        let st = svc.exit_status().await.unwrap();
        let summary = format!(
            "awaiting_cpfp={} pending={:?} claimable={} at={:?} states={:?}",
            st.awaiting_cpfp,
            st.pending_sats,
            st.claimable_sats,
            st.claimable_at_height,
            st.exits
                .iter()
                .map(|e| e
                    .state
                    .split(['(', ' ', '{'])
                    .next()
                    .unwrap_or("")
                    .to_string())
                .collect::<Vec<_>>()
        );
        if summary != last {
            step(format!("iter {i} h={} {summary}", chain.height()));
            last = summary;
        }
        if st.claimable_sats > 0 && !st.has_pending {
            claimable = st.claimable_sats;
            break;
        }
        chain.mine(1);
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(claimable > 0, "exit never became claimable");

    let claim_txid = svc.drain_exits(String::new()).await.expect("claim");
    step(format!("claim tx {claim_txid} for {claimable} sat"));
    chain.mine(1);
    // progress_exits syncs the on-chain wallet through the bridge (bitcoind).
    svc.sync_exits().await.ok();
    let d = svc.balance_details().await.unwrap();
    step(format!("balance after claim: {d:?}"));
    let onchain_after = onchain.lock().await.balance().total().to_sat();
    step(format!(
        "on-chain wallet: before exit {onchain_before} sat, after claim {onchain_after} sat"
    ));
    // Real fees = exited amount - what came back on-chain.
    let real_fees = est
        .exit_amount_sats
        .saturating_sub(onchain_after.saturating_sub(onchain_before));
    step(format!(
        "exit fees: real {real_fees} sat; shown before exit {} (Bark {}, OZark {:?}); drill shown {drill_shown}",
        est.total_fee_sats, est.bark_total_fee_sats, est.ozark_total_fee_sats
    ));
    assert!(
        est.total_fee_sats >= real_fees,
        "shown exit cost below the real one"
    );
}

async fn spendable_now(svc: &ArkService) -> u64 {
    svc.balance_details().await.unwrap().spendable_sats
}

/// Automatic refresh: a VTXO close to expiry is refreshed by the maintenance
/// pass that runs when the service starts, with no user action.
#[test]
#[ignore]
fn regtest_e2e_auto_refresh() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(run_auto_refresh());
}

async fn run_auto_refresh() {
    let asp = env("OZARK_E2E_ASP");
    let btc = env("OZARK_E2E_BITCOIND");
    let (user, pass) = (env("OZARK_E2E_RPC_USER"), env("OZARK_E2E_RPC_PASS"));
    let miner_wallet = std::env::var("OZARK_E2E_MINER_WALLET").unwrap_or_else(|_| "pod".into());
    let miner = Client::new(
        &format!("{btc}/wallet/{miner_wallet}"),
        Auth::UserPass(user.clone(), pass.clone()),
    )
    .unwrap();
    assert_eq!(
        miner.get_blockchain_info().unwrap().chain,
        Network::Regtest,
        "regtest only"
    );
    let mine_to = miner
        .get_new_address(None, None)
        .unwrap()
        .require_network(Network::Regtest)
        .unwrap();
    let chain = Chain { miner, mine_to };

    let dir: PathBuf =
        std::env::temp_dir().join(format!("ozark-e2e-refresh-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mnemonic = crate::wallet::seed::generate_mnemonic(12)
        .unwrap()
        .to_string();
    let onchain_db = dir.join("ozark-onchain.db");
    let w = crate::onchain::create_wallet(&mnemonic, None, Network::Regtest, &onchain_db).unwrap();
    let onchain: SharedWallet = Arc::new(tokio::sync::Mutex::new(w));
    let cfg = ArkConfig {
        server_address: asp,
        esplora_address: None,
        server_access_token: None,
        network: "regtest".into(),
        bitcoind: Some(BitcoindConfig {
            address: btc,
            cookiefile: None,
            user: Some(user),
            pass: Some(pass),
        }),
    };
    let open = || {
        ArkService::start(
            mnemonic.clone(),
            Network::Regtest,
            dir.join("ozark-wallet.db"),
            cfg.clone(),
            onchain.clone(),
            onchain_db.clone(),
        )
    };

    let svc = open().await.expect("start");
    let addr: Address = crate::onchain::get_new_address(&onchain, &onchain_db)
        .await
        .unwrap()
        .parse::<Address<_>>()
        .unwrap()
        .require_network(Network::Regtest)
        .unwrap();
    chain.send(&addr, 300_000);
    chain.mine(2);
    svc.board_from_onchain(100_000).await.expect("board");
    for _ in 0..30 {
        chain.mine(1);
        svc.sync().await.unwrap();
        if svc.balance_details().await.unwrap().spendable_sats > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    let v = svc.list_vtxos().await.unwrap();
    step(format!("boarded: {v:?}, height {}", chain.height()));
    let expiry = v[0].expiry_height as u64;
    drop(svc);
    tokio::time::sleep(Duration::from_secs(2)).await;

    // Bring the VTXO within the refresh threshold (12 blocks on regtest).
    let target = expiry - 8;
    while chain.height() < target {
        chain.mine((target - chain.height()).min(500));
    }
    step(format!(
        "mined to {} (expiry {expiry}); reopening OZark",
        chain.height()
    ));

    let svc = open().await.expect("reopen");
    let mut done = None;
    for _ in 0..90 {
        let m = svc.maintenance_status();
        if m.passes >= 1 {
            done = Some(m);
            break;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    let m = done.expect("no maintenance pass within 3 min");
    step(format!("maintenance after reopen: {m:?}"));
    chain.mine(1);
    svc.sync().await.unwrap();
    let v = svc.list_vtxos().await.unwrap();
    step(format!("vtxos after maintenance: {v:?}"));
    assert!(m.vtxos_to_refresh >= 1, "Bark should have flagged the VTXO");
    assert!(
        m.refreshed,
        "maintenance should have refreshed: {:?}",
        m.last_errors
    );
    assert!(
        v.iter().all(|x| x.expiry_height as u64 > expiry),
        "new VTXO expires later"
    );
}
