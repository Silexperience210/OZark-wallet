use crate::cost::txs_to_broadcast;
use crate::{
    div_ceil_u128, exit_cost, exit_floor_sats, is_below_floor, sat_u64, wallet_exit_cost,
    ChainContext, GaugeParams, ParamsError, SovereigntyFlags, SovereigntyState, StateTally,
    VtxoAssessment, VtxoInput, VtxoOrigin, WalletGauge,
};

fn assess_unchecked(input: &VtxoInput, ctx: &ChainContext, params: &GaugeParams) -> VtxoAssessment {
    let cost = exit_cost(input, ctx, params);

    let blocks_to_expiry = i64::from(input.expiry_height) - i64::from(ctx.tip_height);
    let blocks_needed = u32::from(txs_to_broadcast(input))
        .saturating_mul(params.blocks_per_exit_tx)
        .saturating_add(params.exit_safety_margin_blocks);

    // Bark considère un VTXO à rafraîchir obligatoirement dès `expiry_height <= tip`.
    let expired = blocks_to_expiry <= 0;
    let deadline_missed = !expired && blocks_to_expiry < i64::from(blocks_needed);
    let warning = i64::from(params.expiry_warning_blocks.max(blocks_needed));
    let expiring_soon = !expired && blocks_to_expiry <= warning;

    let pending_refresh = matches!(input.origin, VtxoOrigin::OutOfRound | VtxoOrigin::Unknown);
    let below_floor = is_below_floor(input.amount_sats, cost.total_sats, params.floor_threshold_bps);
    let unclaimable_dust =
        input.amount_sats.saturating_sub(cost.claim_fee_sats) < params.dust_limit_sats;

    let flags = SovereigntyFlags {
        pending_refresh,
        below_floor,
        unclaimable_dust,
        expiring_soon,
        exit_deadline_missed: deadline_missed,
        expired,
    };

    // État principal : la condition la plus grave l'emporte.
    let state = if expired {
        SovereigntyState::Expired
    } else if expiring_soon {
        SovereigntyState::ExpiringSoon
    } else if below_floor || unclaimable_dust {
        SovereigntyState::BelowExitFloor
    } else if pending_refresh {
        SovereigntyState::PendingRefresh
    } else {
        SovereigntyState::Sovereign
    };

    let recoverable_without_operator =
        !expired && !deadline_missed && !pending_refresh && !below_floor && !unclaimable_dust;

    let cost_ratio_bps = if input.amount_sats == 0 {
        None
    } else {
        Some(sat_u64(div_ceil_u128(
            u128::from(cost.total_sats) * 10_000,
            u128::from(input.amount_sats),
        )))
    };

    VtxoAssessment {
        id: input.id.clone(),
        amount_sats: input.amount_sats,
        state,
        flags,
        cost,
        exit_floor_sats: exit_floor_sats(cost.total_sats, params.floor_threshold_bps),
        cost_ratio_bps,
        blocks_to_expiry,
        blocks_needed_to_exit: blocks_needed,
        net_recoverable_sats: input.amount_sats.saturating_sub(cost.total_sats),
        recoverable_without_operator,
    }
}

/// Classe un VTXO et calcule son coût de sortie.
pub fn assess_vtxo(
    input: &VtxoInput,
    ctx: &ChainContext,
    params: &GaugeParams,
) -> Result<VtxoAssessment, ParamsError> {
    params.validate()?;
    Ok(assess_unchecked(input, ctx, params))
}

/// Jauge du wallet : évaluation de chaque VTXO, agrégats, part souveraine et
/// coût de sortie groupé des VTXO non expirés.
pub fn assess_wallet(
    inputs: &[VtxoInput],
    ctx: &ChainContext,
    params: &GaugeParams,
) -> Result<WalletGauge, ParamsError> {
    params.validate()?;

    let vtxos: Vec<VtxoAssessment> =
        inputs.iter().map(|i| assess_unchecked(i, ctx, params)).collect();

    let mut total: u64 = 0;
    let mut sovereign: u64 = 0;
    let mut sovereign_net: u64 = 0;
    let mut by_state: Vec<StateTally> = SovereigntyState::ALL
        .iter()
        .map(|&state| StateTally { state, count: 0, amount_sats: 0 })
        .collect();

    for a in &vtxos {
        total = total.saturating_add(a.amount_sats);
        if a.recoverable_without_operator {
            sovereign = sovereign.saturating_add(a.amount_sats);
            sovereign_net = sovereign_net.saturating_add(a.net_recoverable_sats);
        }
        let tally = by_state
            .iter_mut()
            .find(|t| t.state == a.state)
            .expect("ALL covers every state");
        tally.count = tally.count.saturating_add(1);
        tally.amount_sats = tally.amount_sats.saturating_add(a.amount_sats);
    }

    let sovereign_share_bps = if total == 0 {
        None
    } else {
        // Arrondi vers le bas : la jauge ne surestime jamais la part souveraine.
        Some(u32::try_from(u128::from(sovereign) * 10_000 / u128::from(total)).unwrap_or(10_000))
    };

    let live = inputs
        .iter()
        .zip(&vtxos)
        .filter(|(_, a)| !a.flags.expired)
        .map(|(i, _)| i);
    let batched = wallet_exit_cost(live, ctx, params);

    Ok(WalletGauge {
        total_sats: total,
        sovereign_sats: sovereign,
        sovereign_net_sats: sovereign_net,
        sovereign_share_bps,
        by_state,
        wallet_exit_floor_sats: exit_floor_sats(batched.total_sats, params.floor_threshold_bps),
        onchain_funding_needed_sats: batched.broadcast_fee_sats,
        batched_exit_cost: batched,
        vtxos,
    })
}
