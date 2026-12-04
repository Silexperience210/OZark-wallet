//! Sovereignty gauge and exit drill: glue between Bark's VTXOs and the pure
//! `maille-gauge` crate.
//!
//! Costs are never Bark's estimate alone. On regtest Bark priced a whole exit
//! at 0.1 sat/vB (90 sat) while its own CPFP children paid packages at the
//! 1 sat/vB relay minimum (650 sat real, about 7x more). OZark therefore prices
//! every exit itself, with the transaction sizes measured from Bark's code
//! (Maille, `B-cout-sortie/resultats.md`) and fee rates floored at the relay
//! minimum, and shows the higher of its figure and Bark's.

use maille_gauge::drill::DrillReport;
use maille_gauge::{ChainContext, ExitCost, FeeRate, GaugeParams, WalletGauge};

/// Relay minimum (1 sat/vB): the floor Bark's CPFP packages actually pay.
pub const MIN_RELAY_SAT_PER_KVB: u64 = 1_000;

/// Bark's exit estimate is flagged when it is this far below OZark's
/// (percent of OZark's figure). Threshold from spec-jauge.md §5, to calibrate.
pub const BARK_GAP_FLAG_PERCENT: u64 = 25;

/// Gauge parameters with the transaction sizes of `resultats.md` (derived
/// from the structures Bark builds, cross-checked with two code constants).
pub fn params() -> GaugeParams {
    GaugeParams {
        // Only used when Bark has no cached chain weight: a full tree node
        // (1 input, 4 P2TR outputs + P2A anchor) = 253 vB, the largest exit tx.
        default_exit_tx_vbytes: 253,
        // CPFP child: P2A input + P2TR key-spend input -> 1 P2TR = 609 WU = 152.25 vB.
        cpfp_child_vbytes: 153,
        // Claim of one VTXO = 518 WU = 129.5 vB; each extra VTXO adds 304 WU = 76 vB.
        claim_input_vbytes: 76,
        claim_fixed_vbytes: 54,
        // Bark's own broadcast margin (x1.2) is kept on top of the real sizes.
        ..GaugeParams::default()
    }
}

fn floored(rate: bitcoin::FeeRate) -> FeeRate {
    // 1 sat/kWU = 4 sat/kvB.
    let kvb = rate.to_sat_per_kwu().saturating_mul(4);
    FeeRate::from_sat_per_kvb(kvb.max(MIN_RELAY_SAT_PER_KVB))
}

/// Chain context for the gauge: broadcast at Bark's `fast` rate (its default
/// exit rate), claim at `regular`, both floored at the relay minimum.
pub fn chain_context(tip: u32, fast: bitcoin::FeeRate, regular: bitcoin::FeeRate) -> ChainContext {
    ChainContext {
        tip_height: tip,
        broadcast_feerate: floored(fast),
        claim_feerate: floored(regular),
    }
}

/// OZark's exit cost next to Bark's, and the figure shown: the higher one.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CostComparison {
    pub local_broadcast_sats: u64,
    pub local_claim_sats: u64,
    pub local_total_sats: u64,
    pub bark_broadcast_sats: Option<u64>,
    pub bark_claim_sats: Option<u64>,
    pub bark_total_sats: Option<u64>,
    /// Why Bark's estimate is missing, if it is.
    pub bark_error: Option<String>,
    /// On-chain funds to hold for the broadcast leg: max of both.
    pub shown_broadcast_sats: u64,
    /// Displayed cost: max of both totals.
    pub shown_total_sats: u64,
    /// Bark's total is more than [`BARK_GAP_FLAG_PERCENT`] below OZark's.
    pub bark_far_below: bool,
}

/// Combine OZark's cost with Bark's `(broadcast, claim)` estimate.
pub fn compare(local: &ExitCost, bark: Result<(u64, u64), String>) -> CostComparison {
    let (bb, bc, err) = match bark {
        Ok((b, c)) => (Some(b), Some(c), None),
        Err(e) => (None, None, Some(e)),
    };
    let bark_total = match (bb, bc) {
        (Some(b), Some(c)) => Some(b.saturating_add(c)),
        _ => None,
    };
    let bark_far_below = bark_total.is_some_and(|b| {
        u128::from(b) * 100 < u128::from(local.total_sats) * u128::from(100 - BARK_GAP_FLAG_PERCENT)
    });
    CostComparison {
        local_broadcast_sats: local.broadcast_fee_sats,
        local_claim_sats: local.claim_fee_sats,
        local_total_sats: local.total_sats,
        bark_broadcast_sats: bb,
        bark_claim_sats: bc,
        bark_total_sats: bark_total,
        bark_error: err,
        shown_broadcast_sats: local.broadcast_fee_sats.max(bb.unwrap_or(0)),
        shown_total_sats: local.total_sats.max(bark_total.unwrap_or(0)),
        bark_far_below,
    }
}

/// Exit floor (the gauge's 5 % threshold) for a cost.
pub fn floor_for(cost_sats: u64) -> u64 {
    maille_gauge::exit_floor_sats(cost_sats, params().floor_threshold_bps)
}

/// What the Ark screen shows.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SovereigntyReport {
    pub gauge: WalletGauge,
    pub tip_height: u32,
    pub broadcast_feerate_sat_vb: u64,
    pub claim_feerate_sat_vb: u64,
    /// Exit of every live VTXO in one go (single grouped claim).
    pub wallet_exit: CostComparison,
    /// Exit floor computed on `wallet_exit.shown_total_sats`.
    pub wallet_exit_floor_sats: u64,
    pub onchain_confirmed_sats: u64,
    /// VTXOs Bark tracks that were left out because their exit already started.
    pub vtxos_already_exiting: usize,
}

/// One VTXO's dry-run exit result.
#[derive(Debug, Clone, serde::Serialize)]
pub struct DrillResult {
    pub report: DrillReport,
    pub cost: CostComparison,
    pub tip_height: u32,
    pub ran_at: u64,
    /// Always true: the drill builds and checks, it never signs or broadcasts.
    pub nothing_broadcast: bool,
}

/// Fee rate in whole sat/vB (rounded up) for display.
pub fn sat_vb(rate: FeeRate) -> u64 {
    rate.sat_per_kvb().div_ceil(1000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use maille_gauge::{exit_cost, VtxoInput, VtxoOrigin};

    fn rate(sat_vb: u64) -> bitcoin::FeeRate {
        bitcoin::FeeRate::from_sat_per_vb(sat_vb).unwrap()
    }

    #[test]
    fn rates_are_floored_at_relay_minimum() {
        let ctx = chain_context(100, bitcoin::FeeRate::from_sat_per_kwu(25), rate(3));
        assert_eq!(ctx.broadcast_feerate.sat_per_kvb(), 1_000); // 0.1 sat/vB -> 1
        assert_eq!(ctx.claim_feerate.sat_per_kvb(), 3_000);
    }

    /// The regtest exit of `D-pod/journal.md` (round VTXO, two exit txs of 167
    /// and 165 vB): real fees 650 sat, Bark's estimate 90 sat. OZark's figure
    /// must cover the real cost and be the one shown.
    #[test]
    fn regtest_exit_is_not_underestimated() {
        let v = VtxoInput {
            id: "x".into(),
            amount_sats: 495_254,
            expiry_height: 10_000,
            exit_depth: 2,
            exit_tx_weight_wu: Some((167 + 165) * 4),
            unconfirmed_exit_txs: None,
            origin: VtxoOrigin::Round,
        };
        let ctx = chain_context(500, bitcoin::FeeRate::from_sat_per_kwu(25), rate(0));
        let local = exit_cost(&v, &ctx, &params());
        assert!(local.total_sats >= 650, "local {}", local.total_sats);
        let c = compare(&local, Ok((77, 13)));
        assert_eq!(c.shown_total_sats, local.total_sats);
        assert!(c.bark_far_below);
        assert_eq!(c.bark_total_sats, Some(90));
    }

    #[test]
    fn shown_cost_is_the_higher_of_both() {
        let local = ExitCost {
            txs_to_broadcast: 1,
            broadcast_vbytes: 277,
            broadcast_fee_sats: 333,
            claim_vbytes: 130,
            claim_fee_sats: 130,
            total_sats: 463,
        };
        let c = compare(&local, Ok((900, 100)));
        assert_eq!(c.shown_total_sats, 1_000);
        assert_eq!(c.shown_broadcast_sats, 900);
        assert!(!c.bark_far_below);
        let c = compare(&local, Err("offline".into()));
        assert_eq!(c.shown_total_sats, 463);
        assert_eq!(c.bark_error.as_deref(), Some("offline"));
        assert!(!c.bark_far_below);
    }

    #[test]
    fn sizes_match_resultats() {
        let p = params();
        // Claim of one VTXO: 129.5 vB rounded up.
        assert_eq!(p.claim_fixed_vbytes + p.claim_input_vbytes, 130);
        assert!(p.validate().is_ok());
        assert_eq!(floor_for(463), 9_260);
    }
}
