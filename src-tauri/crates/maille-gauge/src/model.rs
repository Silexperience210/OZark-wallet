use crate::FeeRate;

/// Origine d'un VTXO, du point de vue de la confiance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum VtxoOrigin {
    /// Issu d'un tour ou d'un board : chaîne sans transition arkoor.
    Round,
    /// Contient au moins une transition hors tour (arkoor) signée par un tiers :
    /// dépend de l'honnêteté de l'expéditeur et de l'opérateur jusqu'au refresh.
    OutOfRound,
    /// Transitions hors tour dont tous les cosignataires client sont des clés du
    /// wallet (monnaie rendue de ses propres envois).
    OwnOutOfRound,
    /// Inconnue : traitée de façon conservatrice comme `OutOfRound`.
    Unknown,
}

/// Données d'entrée pour un VTXO, telles que l'intégration les extrait du wallet.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct VtxoInput {
    pub id: String,
    pub amount_sats: u64,
    pub expiry_height: u32,
    /// Nombre total de transactions de la chaîne de sortie (Bark : `exit_depth`).
    pub exit_depth: u16,
    /// Somme des poids de la chaîne de sortie (Bark : `exit_tx_weight`), si connue.
    pub exit_tx_weight_wu: Option<u64>,
    /// Transactions de la chaîne pas encore confirmées, si connu ; sinon
    /// `exit_depth` est utilisé. Borné à `exit_depth`.
    pub unconfirmed_exit_txs: Option<u16>,
    pub origin: VtxoOrigin,
}

/// État de la chaîne et des frais au moment du calcul.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ChainContext {
    pub tip_height: u32,
    /// Feerate de diffusion des transactions de sortie (CPFP). Bark : `fast`.
    pub broadcast_feerate: FeeRate,
    /// Feerate du claim final. Bark : `regular`.
    pub claim_feerate: FeeRate,
}

/// État principal d'un VTXO, par gravité croissante.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum SovereigntyState {
    Sovereign,
    PendingRefresh,
    BelowExitFloor,
    ExpiringSoon,
    Expired,
}

impl SovereigntyState {
    pub const ALL: [SovereigntyState; 5] = [
        SovereigntyState::Sovereign,
        SovereigntyState::PendingRefresh,
        SovereigntyState::BelowExitFloor,
        SovereigntyState::ExpiringSoon,
        SovereigntyState::Expired,
    ];
}

/// Toutes les conditions relevées, indépendamment de l'état principal retenu.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SovereigntyFlags {
    pub pending_refresh: bool,
    pub below_floor: bool,
    /// Montant moins claim < seuil de poussière : la sortie de claim serait refusée.
    pub unclaimable_dust: bool,
    pub expiring_soon: bool,
    /// Il reste moins de blocs avant expiration que le délai de sortie estimé.
    pub exit_deadline_missed: bool,
    pub expired: bool,
}

/// Décomposition du coût d'une sortie unilatérale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ExitCost {
    pub txs_to_broadcast: u32,
    /// Transactions de sortie + enfants CPFP.
    pub broadcast_vbytes: u64,
    /// Payé depuis des fonds on-chain confirmés, marge incluse.
    pub broadcast_fee_sats: u64,
    pub claim_vbytes: u64,
    /// Prélevé sur le montant récupéré.
    pub claim_fee_sats: u64,
    pub total_sats: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct VtxoAssessment {
    pub id: String,
    pub amount_sats: u64,
    pub state: SovereigntyState,
    pub flags: SovereigntyFlags,
    pub cost: ExitCost,
    /// Montant minimal pour que la sortie coûte au plus le seuil.
    pub exit_floor_sats: u64,
    /// Coût / montant en points de base ; `None` si le montant est nul.
    pub cost_ratio_bps: Option<u64>,
    /// Négatif si expiré.
    pub blocks_to_expiry: i64,
    pub blocks_needed_to_exit: u32,
    /// `amount - total_cost`, borné à 0.
    pub net_recoverable_sats: u64,
    /// Vrai si la sortie sans l'opérateur est à la fois possible, dans les temps,
    /// sans dépendance à un tiers et sous le seuil de coût.
    pub recoverable_without_operator: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct StateTally {
    pub state: SovereigntyState,
    pub count: u32,
    pub amount_sats: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct WalletGauge {
    pub vtxos: Vec<VtxoAssessment>,
    pub total_sats: u64,
    /// Somme des montants des VTXO `recoverable_without_operator`.
    pub sovereign_sats: u64,
    /// Idem, nets du coût de sortie individuel.
    pub sovereign_net_sats: u64,
    /// `sovereign_sats / total_sats` en points de base ; `None` si solde nul.
    pub sovereign_share_bps: Option<u32>,
    pub by_state: Vec<StateTally>,
    /// Coût de sortie de tous les VTXO vivants (non expirés) en un seul claim groupé.
    pub batched_exit_cost: ExitCost,
    /// Plancher de sortie au niveau du wallet, pour `batched_exit_cost`.
    pub wallet_exit_floor_sats: u64,
    /// Fonds on-chain confirmés nécessaires pour financer la diffusion.
    pub onchain_funding_needed_sats: u64,
}
