use maille_gauge::drill::{evaluate_drill, AnchorCheck, DrillFacts, DrillIssue};
use maille_gauge::*;

const TIP: u32 = 800_000;

fn ctx(sat_per_vb: u64) -> ChainContext {
    ChainContext {
        tip_height: TIP,
        broadcast_feerate: FeeRate::from_sat_per_vb(sat_per_vb),
        claim_feerate: FeeRate::from_sat_per_vb(sat_per_vb),
    }
}

fn vtxo(id: &str, amount: u64, depth: u16, expiry: u32, origin: VtxoOrigin) -> VtxoInput {
    VtxoInput {
        id: id.into(),
        amount_sats: amount,
        expiry_height: expiry,
        exit_depth: depth,
        exit_tx_weight_wu: None,
        unconfirmed_exit_txs: None,
        origin,
    }
}

fn p() -> GaugeParams {
    GaugeParams::default()
}

fn far() -> u32 {
    TIP + 10_000
}

// ---------------------------------------------------------------- coût

#[test]
fn reference_cost_depth_3_at_10_sat_vb() {
    let v = vtxo("a", 1_000_000, 3, far(), VtxoOrigin::Round);
    let c = exit_cost(&v, &ctx(10), &p());
    // 3 × (200 + 153) = 1059 vB → 10 590 sat × 1,2 = 12 708
    assert_eq!(c.txs_to_broadcast, 3);
    assert_eq!(c.broadcast_vbytes, 1059);
    assert_eq!(c.broadcast_fee_sats, 12_708);
    // claim : 54 + 84 = 138 vB → 1 380
    assert_eq!(c.claim_vbytes, 138);
    assert_eq!(c.claim_fee_sats, 1_380);
    assert_eq!(c.total_sats, 14_088);

    let a = assess_vtxo(&v, &ctx(10), &p()).unwrap();
    assert_eq!(a.exit_floor_sats, 281_760);
    assert_eq!(a.cost_ratio_bps, Some(141));
    assert_eq!(a.net_recoverable_sats, 985_912);
    assert_eq!(a.blocks_needed_to_exit, 15);
    assert_eq!(a.state, SovereigntyState::Sovereign);
    assert!(a.recoverable_without_operator);
}

#[test]
fn real_weight_replaces_template_and_is_prorated() {
    let mut v = vtxo("w", 1_000_000, 2, far(), VtxoOrigin::Round);
    v.exit_tx_weight_wu = Some(1000); // 250 vB
    let c = exit_cost(&v, &ctx(10), &p());
    assert_eq!(c.broadcast_vbytes, 250 + 2 * 153);
    assert_eq!(c.broadcast_fee_sats, 6_672);
    assert_eq!(c.total_sats, 8_052);

    v.unconfirmed_exit_txs = Some(1);
    let c = exit_cost(&v, &ctx(10), &p());
    assert_eq!(c.txs_to_broadcast, 1);
    assert_eq!(c.broadcast_vbytes, 125 + 153);
    assert_eq!(c.total_sats, 3_336 + 1_380);
}

#[test]
fn margin_is_parametric() {
    let v = vtxo("m", 1_000_000, 3, far(), VtxoOrigin::Round);
    let params = GaugeParams { broadcast_margin_permille: 1000, ..p() };
    assert_eq!(exit_cost(&v, &ctx(10), &params).broadcast_fee_sats, 10_590);
}

// ---------------------------------------------------------------- profondeur 0

#[test]
fn depth_zero_costs_only_the_claim() {
    let v = vtxo("d0", 100_000, 0, far(), VtxoOrigin::Round);
    let a = assess_vtxo(&v, &ctx(10), &p()).unwrap();
    assert_eq!(a.cost.txs_to_broadcast, 0);
    assert_eq!(a.cost.broadcast_vbytes, 0);
    assert_eq!(a.cost.broadcast_fee_sats, 0);
    assert_eq!(a.cost.total_sats, 1_380);
    assert_eq!(a.exit_floor_sats, 27_600);
    assert_eq!(a.blocks_needed_to_exit, 12);
    assert_eq!(a.state, SovereigntyState::Sovereign);
}

#[test]
fn depth_zero_ignores_inconsistent_weight_and_unconfirmed() {
    let mut v = vtxo("d0b", 100_000, 0, far(), VtxoOrigin::Round);
    v.exit_tx_weight_wu = Some(4_000);
    v.unconfirmed_exit_txs = Some(5);
    let c = exit_cost(&v, &ctx(10), &p());
    assert_eq!(c.txs_to_broadcast, 0);
    assert_eq!(c.broadcast_vbytes, 0);
}

// ---------------------------------------------------------------- solde nul

#[test]
fn empty_wallet() {
    let g = assess_wallet(&[], &ctx(10), &p()).unwrap();
    assert_eq!(g.total_sats, 0);
    assert_eq!(g.sovereign_sats, 0);
    assert_eq!(g.sovereign_share_bps, None);
    assert_eq!(g.batched_exit_cost, ExitCost::default());
    assert_eq!(g.wallet_exit_floor_sats, 0);
    assert_eq!(g.onchain_funding_needed_sats, 0);
    assert!(g.by_state.iter().all(|t| t.count == 0));
}

#[test]
fn zero_amount_vtxo() {
    let v = vtxo("z", 0, 3, far(), VtxoOrigin::Round);
    let a = assess_vtxo(&v, &ctx(10), &p()).unwrap();
    assert_eq!(a.cost_ratio_bps, None);
    assert_eq!(a.state, SovereigntyState::BelowExitFloor);
    assert!(a.flags.below_floor && a.flags.unclaimable_dust);
    assert_eq!(a.net_recoverable_sats, 0);
    assert!(!a.recoverable_without_operator);

    let g = assess_wallet(&[v], &ctx(10), &p()).unwrap();
    assert_eq!(g.total_sats, 0);
    assert_eq!(g.sovereign_share_bps, None);
}

// ---------------------------------------------------------------- plancher

#[test]
fn floor_boundary_is_exact() {
    let at = vtxo("at", 281_760, 3, far(), VtxoOrigin::Round);
    let under = vtxo("under", 281_759, 3, far(), VtxoOrigin::Round);
    let a = assess_vtxo(&at, &ctx(10), &p()).unwrap();
    let b = assess_vtxo(&under, &ctx(10), &p()).unwrap();
    assert_eq!(a.state, SovereigntyState::Sovereign);
    assert_eq!(b.state, SovereigntyState::BelowExitFloor);
    assert!(!b.recoverable_without_operator);
}

#[test]
fn dust_after_claim_is_below_floor_even_at_zero_cost_threshold() {
    // Seuil 100 % : seule la règle de poussière peut déclasser.
    let params = GaugeParams { floor_threshold_bps: 10_000, ..p() };
    let v = vtxo("dust", 1_700, 0, far(), VtxoOrigin::Round);
    let a = assess_vtxo(&v, &ctx(10), &params).unwrap(); // 1700 − 1380 = 320 < 330
    assert!(!a.flags.below_floor);
    assert!(a.flags.unclaimable_dust);
    assert_eq!(a.state, SovereigntyState::BelowExitFloor);
}

// ---------------------------------------------------------------- feerate extrême

#[test]
fn zero_feerate_costs_nothing() {
    let v = vtxo("f0", 330, 5, far(), VtxoOrigin::Round);
    let a = assess_vtxo(&v, &ctx(0), &p()).unwrap();
    assert_eq!(a.cost.total_sats, 0);
    assert_eq!(a.exit_floor_sats, 0);
    assert_eq!(a.cost_ratio_bps, Some(0));
    assert_eq!(a.state, SovereigntyState::Sovereign);

    let v = vtxo("f0d", 329, 5, far(), VtxoOrigin::Round);
    assert_eq!(assess_vtxo(&v, &ctx(0), &p()).unwrap().state, SovereigntyState::BelowExitFloor);
}

#[test]
fn extreme_feerate_saturates_without_panic() {
    let c = ChainContext {
        tip_height: TIP,
        broadcast_feerate: FeeRate::from_sat_per_kvb(u64::MAX),
        claim_feerate: FeeRate::from_sat_per_vb(u64::MAX),
    };
    let mut v = vtxo("x", u64::MAX, u16::MAX, u32::MAX, VtxoOrigin::Round);
    v.exit_tx_weight_wu = Some(u64::MAX);
    let a = assess_vtxo(&v, &c, &p()).unwrap();
    assert_eq!(a.cost.broadcast_fee_sats, u64::MAX);
    // Feerate saturé à u64::MAX sat/kvB : 138 vB → ⌈u64::MAX × 138 / 1000⌉, pas saturé.
    assert_eq!(a.cost.claim_fee_sats, 2_545_650_682_171_918_123);
    assert_eq!(a.cost.total_sats, u64::MAX);
    assert_eq!(a.exit_floor_sats, u64::MAX);
    assert_eq!(a.state, SovereigntyState::BelowExitFloor);
    assert_eq!(a.net_recoverable_sats, 0);

    let g = assess_wallet(&[v.clone(), v], &c, &p()).unwrap();
    assert_eq!(g.total_sats, u64::MAX);
    assert_eq!(g.batched_exit_cost.total_sats, u64::MAX);
    assert_eq!(g.sovereign_share_bps, Some(0));
}

#[test]
fn high_but_realistic_feerate_pushes_small_vtxos_under_floor() {
    let v = vtxo("h", 1_000_000, 3, far(), VtxoOrigin::Round);
    assert_eq!(assess_vtxo(&v, &ctx(10), &p()).unwrap().state, SovereigntyState::Sovereign);
    // 500 sat/vB : coût 704 400 sat, plancher 14 088 000
    let a = assess_vtxo(&v, &ctx(500), &p()).unwrap();
    assert_eq!(a.cost.total_sats, 704_400);
    assert_eq!(a.state, SovereigntyState::BelowExitFloor);
}

// ---------------------------------------------------------------- expiration

#[test]
fn expiry_at_tip_or_past_is_expired() {
    for expiry in [TIP, TIP - 1, 0] {
        let v = vtxo("e", 1_000_000, 3, expiry, VtxoOrigin::OutOfRound);
        let a = assess_vtxo(&v, &ctx(10), &p()).unwrap();
        assert_eq!(a.state, SovereigntyState::Expired, "expiry={expiry}");
        assert!(a.flags.expired);
        assert!(!a.flags.expiring_soon);
        assert!(!a.recoverable_without_operator);
        assert!(a.blocks_to_expiry <= 0);
    }
}

#[test]
fn expiring_soon_window() {
    let soon = vtxo("s", 1_000_000, 3, TIP + 144, VtxoOrigin::Round);
    let later = vtxo("l", 1_000_000, 3, TIP + 145, VtxoOrigin::Round);
    let a = assess_vtxo(&soon, &ctx(10), &p()).unwrap();
    assert_eq!(a.state, SovereigntyState::ExpiringSoon);
    assert!(a.recoverable_without_operator, "encore récupérable si on agit");
    assert_eq!(assess_vtxo(&later, &ctx(10), &p()).unwrap().state, SovereigntyState::Sovereign);
}

#[test]
fn exit_deadline_missed_is_not_sovereign() {
    // 3 tx + 12 blocs de marge = 15 blocs nécessaires, 10 disponibles.
    let v = vtxo("dl", 1_000_000, 3, TIP + 10, VtxoOrigin::Round);
    let a = assess_vtxo(&v, &ctx(10), &p()).unwrap();
    assert_eq!(a.state, SovereigntyState::ExpiringSoon);
    assert!(a.flags.exit_deadline_missed);
    assert!(!a.recoverable_without_operator);
}

#[test]
fn deep_chain_widens_warning_window() {
    // 200 tx : 212 blocs nécessaires > fenêtre d'alerte de 144.
    let v = vtxo("deep", 100_000_000, 200, TIP + 200, VtxoOrigin::Round);
    let a = assess_vtxo(&v, &ctx(1), &p()).unwrap();
    assert_eq!(a.blocks_needed_to_exit, 212);
    assert_eq!(a.state, SovereigntyState::ExpiringSoon);
    assert!(a.flags.exit_deadline_missed);
}

// ---------------------------------------------------------------- origine

#[test]
fn origin_drives_pending_refresh() {
    let c = ctx(10);
    let s = |o| assess_vtxo(&vtxo("o", 1_000_000, 3, far(), o), &c, &p()).unwrap();
    assert_eq!(s(VtxoOrigin::OutOfRound).state, SovereigntyState::PendingRefresh);
    assert_eq!(s(VtxoOrigin::Unknown).state, SovereigntyState::PendingRefresh);
    assert_eq!(s(VtxoOrigin::OwnOutOfRound).state, SovereigntyState::Sovereign);
    assert!(!s(VtxoOrigin::OutOfRound).recoverable_without_operator);
}

#[test]
fn severity_order_keeps_all_flags() {
    let v = vtxo("p", 10_000, 3, far(), VtxoOrigin::OutOfRound);
    let a = assess_vtxo(&v, &ctx(10), &p()).unwrap();
    assert_eq!(a.state, SovereigntyState::BelowExitFloor);
    assert!(a.flags.pending_refresh && a.flags.below_floor);
}

// ---------------------------------------------------------------- agrégat

#[test]
fn wallet_aggregate_and_batched_claim() {
    let vs = [
        vtxo("a", 1_000_000, 3, far(), VtxoOrigin::Round),
        vtxo("b", 1_000_000, 3, far(), VtxoOrigin::Round),
        vtxo("c", 500_000, 3, far(), VtxoOrigin::OutOfRound),
    ];
    let g = assess_wallet(&vs, &ctx(10), &p()).unwrap();
    assert_eq!(g.total_sats, 2_500_000);
    assert_eq!(g.sovereign_sats, 2_000_000);
    assert_eq!(g.sovereign_net_sats, 1_971_824);
    assert_eq!(g.sovereign_share_bps, Some(8_000));
    assert_eq!(g.batched_exit_cost.txs_to_broadcast, 9);
    assert_eq!(g.batched_exit_cost.broadcast_fee_sats, 38_124);
    assert_eq!(g.batched_exit_cost.claim_vbytes, 54 + 3 * 84);
    assert_eq!(g.batched_exit_cost.total_sats, 41_184);
    assert!(g.batched_exit_cost.total_sats < 3 * 14_088);
    assert_eq!(g.wallet_exit_floor_sats, 823_680);
    assert_eq!(g.onchain_funding_needed_sats, 38_124);
    let tally = |s| g.by_state.iter().find(|t| t.state == s).copied().unwrap();
    assert_eq!(tally(SovereigntyState::Sovereign).count, 2);
    assert_eq!(tally(SovereigntyState::PendingRefresh).amount_sats, 500_000);
}

#[test]
fn share_rounds_down_and_batched_excludes_expired() {
    let vs = [
        vtxo("ok", 1_000_000, 3, far(), VtxoOrigin::Round),
        vtxo("pend", 1_000_000, 3, far(), VtxoOrigin::OutOfRound),
        vtxo("dead", 1_000_000, 3, TIP, VtxoOrigin::Round),
    ];
    let g = assess_wallet(&vs, &ctx(10), &p()).unwrap();
    assert_eq!(g.sovereign_share_bps, Some(3_333));
    assert_eq!(g.batched_exit_cost.txs_to_broadcast, 6);
}

// ---------------------------------------------------------------- paramètres

#[test]
fn invalid_params_are_rejected() {
    let v = vtxo("a", 1, 0, far(), VtxoOrigin::Round);
    let bad = |params: GaugeParams| assess_vtxo(&v, &ctx(1), &params).unwrap_err();
    assert_eq!(bad(GaugeParams { floor_threshold_bps: 0, ..p() }), ParamsError::ZeroFloorThreshold);
    assert_eq!(
        bad(GaugeParams { floor_threshold_bps: 10_001, ..p() }),
        ParamsError::FloorThresholdAbove100Percent
    );
    assert_eq!(bad(GaugeParams { broadcast_margin_permille: 999, ..p() }), ParamsError::MarginBelowOne);
    assert!(assess_wallet(&[], &ctx(1), &GaugeParams { floor_threshold_bps: 0, ..p() }).is_err());
}

#[test]
fn floor_helpers_edge_cases() {
    assert_eq!(exit_floor_sats(0, 500), 0);
    assert_eq!(exit_floor_sats(1, 0), u64::MAX);
    assert_eq!(exit_floor_sats(u64::MAX, 1), u64::MAX);
    assert!(!is_below_floor(0, 0, 500));
    assert!(is_below_floor(0, 1, 500));
    assert!(is_below_floor(u64::MAX, u64::MAX, 500));
}

// ---------------------------------------------------------------- exercice de sortie

fn facts() -> DrillFacts {
    DrillFacts {
        vtxo_id: "drill".into(),
        amount_sats: 1_000_000,
        expiry_height: far(),
        origin: VtxoOrigin::Round,
        exit_depth: 3,
        chain_tx_weights_wu: vec![1000, 600, 500], // 2100 WU = 525 vB
        confirmed_txs: Some(0),
        has_all_witnesses: true,
        is_standard: true,
        all_txs_have_fee_anchor: Some(true),
        anchor_check: AnchorCheck::Valid,
        onchain_confirmed_sats: Some(100_000),
    }
}

#[test]
fn drill_complete_chain_with_real_cost() {
    let r = evaluate_drill(&facts(), &ctx(10), &p()).unwrap();
    assert!(r.chain_verified);
    assert_eq!(r.fundable, Some(true));
    assert!(r.issues.is_empty());
    assert_eq!(r.assessment.cost.broadcast_vbytes, 525 + 3 * 153);
    assert_eq!(r.assessment.cost.broadcast_fee_sats, 11_808);
    assert_eq!(r.assessment.cost.total_sats, 13_188);
}

#[test]
fn drill_detects_broken_chain() {
    let mut f = facts();
    f.has_all_witnesses = false;
    f.chain_tx_weights_wu.pop();
    f.anchor_check = AnchorCheck::Invalid("invalid signature".into());
    let r = evaluate_drill(&f, &ctx(10), &p()).unwrap();
    assert!(!r.chain_verified);
    assert!(r.issues.contains(&DrillIssue::MissingWitnesses));
    assert!(r.issues.contains(&DrillIssue::ChainLengthMismatch { exit_depth: 3, txs_listed: 2 }));
    assert!(r.issues.contains(&DrillIssue::ValidationFailed("invalid signature".into())));
}

#[test]
fn drill_not_run_and_anchor_missing_are_not_verified() {
    let mut f = facts();
    f.anchor_check = AnchorCheck::NotRun("offline".into());
    let r = evaluate_drill(&f, &ctx(10), &p()).unwrap();
    assert!(!r.chain_verified);
    f.anchor_check = AnchorCheck::AnchorNotFound;
    let r = evaluate_drill(&f, &ctx(10), &p()).unwrap();
    assert!(!r.chain_verified);
    assert!(r.issues.contains(&DrillIssue::AnchorNotFound));
}

#[test]
fn drill_underfunded_keeps_chain_verified() {
    let mut f = facts();
    f.onchain_confirmed_sats = Some(100);
    let r = evaluate_drill(&f, &ctx(10), &p()).unwrap();
    assert!(r.chain_verified);
    assert_eq!(r.fundable, Some(false));
    assert!(r.issues.contains(&DrillIssue::InsufficientOnchainFunds {
        needed_sats: 11_808,
        available_sats: 100
    }));
}

#[test]
fn drill_partially_confirmed_and_depth_zero() {
    let mut f = facts();
    f.confirmed_txs = Some(2);
    let r = evaluate_drill(&f, &ctx(10), &p()).unwrap();
    assert_eq!(r.assessment.cost.txs_to_broadcast, 1);
    assert_eq!(r.assessment.cost.broadcast_vbytes, 175 + 153);

    let mut f = facts();
    f.exit_depth = 0;
    f.chain_tx_weights_wu.clear();
    let r = evaluate_drill(&f, &ctx(10), &p()).unwrap();
    assert!(r.chain_verified);
    assert_eq!(r.assessment.cost.total_sats, 1_380);
}
