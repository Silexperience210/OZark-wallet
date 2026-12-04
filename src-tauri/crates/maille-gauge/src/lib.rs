//! # maille-gauge
//!
//! Logique pure de la « jauge de souveraineté » pour un wallet Ark :
//!
//! - coût d'une sortie unilatérale d'un VTXO aux frais du moment ([`exit_cost`]) ;
//! - plancher de sortie : montant sous lequel la sortie coûte plus que le seuil
//!   (5 % par défaut) du montant ([`exit_floor_sats`]) ;
//! - classement de chaque VTXO dans un état ([`SovereigntyState`]) et agrégat
//!   pour le wallet ([`assess_wallet`]) ;
//! - évaluation d'un « exercice de sortie » à blanc à partir de faits collectés
//!   ailleurs ([`drill::evaluate_drill`]).
//!
//! La crate ne fait aucun accès réseau, ne dépend pas de Bark et n'utilise que
//! la bibliothèque standard (serde optionnel via la feature `serde`). Toute
//! l'arithmétique est entière, en `u128` interne, saturée à `u64::MAX` : aucune
//! entrée ne peut provoquer de panique par débordement.
//!
//! Unités : montants en satoshis, tailles en vbytes, poids en weight units (WU),
//! feerate en sat/kvB (1 sat/vB = 1000 sat/kvB), seuils en points de base
//! (500 bps = 5 %), marges en pour-mille (1200 ‰ = ×1,2).

mod cost;
mod classify;
pub mod drill;
mod feerate;
mod model;
mod params;

pub use classify::{assess_vtxo, assess_wallet};
pub use cost::{exit_cost, exit_floor_sats, is_below_floor, wallet_exit_cost};
pub use feerate::FeeRate;
pub use model::{
    ChainContext, ExitCost, StateTally, SovereigntyFlags, SovereigntyState, VtxoAssessment,
    VtxoInput, VtxoOrigin, WalletGauge,
};
pub use params::{GaugeParams, ParamsError};

/// Division entière arrondie au supérieur, en `u128`. `den == 0` donne `u128::MAX`.
pub(crate) fn div_ceil_u128(num: u128, den: u128) -> u128 {
    if den == 0 {
        return u128::MAX;
    }
    num / den + u128::from(num % den != 0)
}

/// Ramène un `u128` dans `u64`, saturé.
pub(crate) fn sat_u64(v: u128) -> u64 {
    u64::try_from(v).unwrap_or(u64::MAX)
}
