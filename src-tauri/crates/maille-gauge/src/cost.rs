use crate::{div_ceil_u128, sat_u64, ChainContext, ExitCost, FeeRate, GaugeParams, VtxoInput};

/// Nombre de transactions de sortie restant à diffuser, borné à `exit_depth`.
pub(crate) fn txs_to_broadcast(input: &VtxoInput) -> u16 {
    let depth = input.exit_depth;
    input.unconfirmed_exit_txs.unwrap_or(depth).min(depth)
}

/// vbytes des transactions parentes (pré-signées) restant à diffuser.
fn parent_vbytes(input: &VtxoInput, params: &GaugeParams) -> u128 {
    let txs = u128::from(txs_to_broadcast(input));
    if txs == 0 {
        return 0;
    }
    match input.exit_tx_weight_wu {
        Some(wu) => {
            let total_vb = div_ceil_u128(u128::from(wu), 4);
            // Au prorata des transactions restantes (approximation quand une
            // partie de la chaîne est déjà confirmée).
            div_ceil_u128(total_vb * txs, u128::from(input.exit_depth))
        }
        None => txs * u128::from(params.default_exit_tx_vbytes),
    }
}

/// Frais de diffusion pour `vbytes` au feerate donné, marge incluse.
fn broadcast_fee(vbytes: u128, feerate: FeeRate, margin_permille: u32) -> u128 {
    let raw = div_ceil_u128(u128::from(feerate.sat_per_kvb()).saturating_mul(vbytes), 1000);
    div_ceil_u128(raw.saturating_mul(u128::from(margin_permille)), 1000)
}

fn assemble(
    txs: u128,
    broadcast_vb: u128,
    claim_vb: u128,
    ctx: &ChainContext,
    params: &GaugeParams,
) -> ExitCost {
    let b_fee = broadcast_fee(broadcast_vb, ctx.broadcast_feerate, params.broadcast_margin_permille);
    let c_fee = div_ceil_u128(
        u128::from(ctx.claim_feerate.sat_per_kvb()).saturating_mul(claim_vb),
        1000,
    );
    ExitCost {
        txs_to_broadcast: u32::try_from(txs).unwrap_or(u32::MAX),
        broadcast_vbytes: sat_u64(broadcast_vb),
        broadcast_fee_sats: sat_u64(b_fee),
        claim_vbytes: sat_u64(claim_vb),
        claim_fee_sats: sat_u64(c_fee),
        total_sats: sat_u64(b_fee.saturating_add(c_fee)),
    }
}

/// Coût d'une sortie unilatérale d'un seul VTXO (claim individuel).
///
/// diffusion = ⌈⌈f_b × (V_parents + n × V_cpfp) / 1000⌉ × m / 1000⌉
/// claim     = ⌈f_c × (V_claim_fixe + V_claim_entrée) / 1000⌉
pub fn exit_cost(input: &VtxoInput, ctx: &ChainContext, params: &GaugeParams) -> ExitCost {
    let txs = u128::from(txs_to_broadcast(input));
    let broadcast_vb = parent_vbytes(input, params)
        .saturating_add(txs.saturating_mul(u128::from(params.cpfp_child_vbytes)));
    let claim_vb =
        u128::from(params.claim_fixed_vbytes).saturating_add(u128::from(params.claim_input_vbytes));
    assemble(txs, broadcast_vb, claim_vb, ctx, params)
}

/// Coût de sortie d'un ensemble de VTXO avec un seul claim groupé
/// (comme `drain_exits` de Bark). Ensemble vide : coût nul.
pub fn wallet_exit_cost<'a, I>(inputs: I, ctx: &ChainContext, params: &GaugeParams) -> ExitCost
where
    I: IntoIterator<Item = &'a VtxoInput>,
{
    let mut txs: u128 = 0;
    let mut broadcast_vb: u128 = 0;
    let mut n: u128 = 0;
    for input in inputs {
        let t = u128::from(txs_to_broadcast(input));
        txs = txs.saturating_add(t);
        broadcast_vb = broadcast_vb
            .saturating_add(parent_vbytes(input, params))
            .saturating_add(t.saturating_mul(u128::from(params.cpfp_child_vbytes)));
        n += 1;
    }
    let claim_vb = if n == 0 {
        0
    } else {
        u128::from(params.claim_fixed_vbytes)
            .saturating_add(n.saturating_mul(u128::from(params.claim_input_vbytes)))
    };
    assemble(txs, broadcast_vb, claim_vb, ctx, params)
}

/// Plus petit montant pour lequel `cost <= seuil × montant`.
/// Coût nul : plancher nul. Seuil nul : `u64::MAX`.
pub fn exit_floor_sats(cost_sats: u64, threshold_bps: u32) -> u64 {
    if cost_sats == 0 {
        return 0;
    }
    sat_u64(div_ceil_u128(
        u128::from(cost_sats) * 10_000,
        u128::from(threshold_bps),
    ))
}

/// Vrai si la sortie coûte strictement plus que le seuil du montant.
pub fn is_below_floor(amount_sats: u64, cost_sats: u64, threshold_bps: u32) -> bool {
    u128::from(cost_sats) * 10_000 > u128::from(amount_sats) * u128::from(threshold_bps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floor_matches_predicate_at_boundary() {
        for (cost, bps) in [(1u64, 500u32), (14_088, 500), (7, 333), (1_000_000, 1), (5, 10_000)] {
            let floor = exit_floor_sats(cost, bps);
            assert!(!is_below_floor(floor, cost, bps), "cost={cost} bps={bps}");
            assert!(is_below_floor(floor - 1, cost, bps), "cost={cost} bps={bps}");
        }
    }
}
