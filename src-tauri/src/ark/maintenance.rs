//! Automatic Ark maintenance while OZark is open.
//!
//! With bark-wallet 0.2, OZark only refreshed VTXOs and claimed incoming
//! Lightning payments when the user pressed a button. A VTXO that is not
//! refreshed before expiry can only be recovered with a unilateral exit, and
//! an unclaimed Lightning receive is eventually cancelled.
//!
//! This task runs on the Ark service's runtime with its own clone of the
//! Bark wallet (bark 0.9 wallets are cheap clones sharing state and doing
//! their own locking), so it never waits in, or blocks, the request queue.
//! At startup, then every [MAINTENANCE_INTERVAL], it:
//! 1. calls `Wallet::sync`: fee rates, mailbox (incoming arkoor), pending
//!    rounds, Lightning sends, **claim of Lightning receives**
//!    (`try_claim_all_lightning_receives`), boards, offboards;
//! 2. if Bark reports VTXOs due for refresh (`get_vtxos_to_refresh`: within
//!    `vtxo_refresh_expiry_threshold` of expiry, or too deep), joins the next
//!    round with `maintenance_refresh`, bounded by [REFRESH_TIMEOUT];
//! 3. if unilateral exits are pending, advances them with CPFP.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use bark::Wallet as BarkWallet;

pub const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Upper bound on waiting for a round to refresh in; the next pass retries.
pub const REFRESH_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Outcome of the last maintenance pass, for the UI.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct MaintenanceStatus {
    pub running: bool,
    pub passes: u64,
    /// Unix time the last pass finished.
    pub last_run_at: Option<u64>,
    /// VTXOs Bark wanted refreshed at the last pass.
    pub vtxos_to_refresh: usize,
    /// Whether the last pass completed a refresh round.
    pub refreshed: bool,
    pub pending_exits: bool,
    /// Errors of the last pass, if any (the pass carries on after each).
    pub last_errors: Vec<String>,
}

pub type SharedStatus = Arc<Mutex<MaintenanceStatus>>;

/// What a pass does after syncing, from what Bark reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    pub refresh: bool,
    pub progress_exits: bool,
}

pub fn plan(vtxos_to_refresh: usize, has_pending_exits: bool) -> Plan {
    Plan {
        refresh: vtxos_to_refresh > 0,
        progress_exits: has_pending_exits,
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn update(status: &SharedStatus, f: impl FnOnce(&mut MaintenanceStatus)) {
    if let Ok(mut s) = status.lock() {
        f(&mut s);
    }
}

/// One maintenance pass. Never fails: errors are logged and recorded.
pub async fn run_once(wallet: &BarkWallet, status: &SharedStatus) {
    update(status, |s| s.running = true);
    let mut errors = Vec::new();

    wallet.sync().await;

    let to_refresh = match wallet.get_vtxos_to_refresh().await {
        Ok(v) => v.len(),
        Err(e) => {
            errors.push(format!("refresh check: {e:#}"));
            0
        }
    };
    let pending_exits = wallet.exit_mgr().has_pending_exits().await;
    let p = plan(to_refresh, pending_exits);

    let mut refreshed = false;
    if p.refresh {
        log::info!("ark maintenance: {to_refresh} VTXO(s) due for refresh, joining next round");
        match tokio::time::timeout(REFRESH_TIMEOUT, wallet.maintenance_refresh()).await {
            Ok(Ok(Some(round))) => {
                log::info!("ark maintenance: refresh round {round:?}");
                refreshed = true;
            }
            Ok(Ok(None)) => {}
            Ok(Err(e)) => errors.push(format!("refresh: {e:#}")),
            Err(_) => errors.push(format!(
                "refresh: no round within {} min, will retry",
                REFRESH_TIMEOUT.as_secs() / 60
            )),
        }
    }

    if p.progress_exits {
        if let Err(e) = super::service::progress_exits(wallet).await {
            errors.push(format!("exits: {e}"));
        }
    }

    for e in &errors {
        log::warn!("ark maintenance: {e}");
    }
    update(status, |s| {
        s.running = false;
        s.passes += 1;
        s.last_run_at = Some(now_secs());
        s.vtxos_to_refresh = to_refresh;
        s.refreshed = refreshed;
        s.pending_exits = pending_exits;
        s.last_errors = errors;
    });
}

/// Run a pass now, then every [MAINTENANCE_INTERVAL], until the runtime of
/// the Ark service shuts down (wallet locked or app closed).
pub async fn run(wallet: BarkWallet, status: SharedStatus) {
    loop {
        run_once(&wallet, &status).await;
        tokio::time::sleep(MAINTENANCE_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_follows_bark_report() {
        assert_eq!(
            plan(0, false),
            Plan {
                refresh: false,
                progress_exits: false
            }
        );
        assert_eq!(
            plan(3, false),
            Plan {
                refresh: true,
                progress_exits: false
            }
        );
        assert_eq!(
            plan(0, true),
            Plan {
                refresh: false,
                progress_exits: true
            }
        );
    }

    #[test]
    fn intervals_are_sane() {
        // A pass must not wait for a round longer than it takes for many
        // passes to go by, and must run well within a block-scale horizon.
        assert!(REFRESH_TIMEOUT >= MAINTENANCE_INTERVAL);
        assert!(MAINTENANCE_INTERVAL <= Duration::from_secs(10 * 60));
    }

    #[test]
    fn status_serializes_for_ui() {
        let s = MaintenanceStatus {
            passes: 2,
            last_errors: vec!["x".into()],
            ..Default::default()
        };
        let j = serde_json::to_value(&s).unwrap();
        assert_eq!(j["passes"], 2);
        assert_eq!(j["last_errors"][0], "x");
    }
}
