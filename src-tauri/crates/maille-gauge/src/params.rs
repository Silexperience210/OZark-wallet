/// Paramètres de la jauge. Tous les gabarits de taille sont des estimations
/// utilisées seulement quand le poids réel n'est pas connu ; voir spec-jauge.md
/// pour leur origine (calcul de structure de transaction, pas une mesure).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct GaugeParams {
    /// Taille d'une transaction de sortie pré-signée quand le poids réel de la
    /// chaîne (`exit_tx_weight_wu`) est inconnu. Estimation : 124 vB (1 sortie +
    /// ancre P2A) à 253 vB (4 sorties + ancre).
    pub default_exit_tx_vbytes: u64,
    /// Enfant CPFP canonique : entrée P2A + entrée P2TR key-spend + sortie P2TR
    /// (même structure que `canonical_cpfp_child_weight` de Bark) ≈ 152,25 vB.
    pub cpfp_child_vbytes: u64,
    /// Une entrée de claim (dépense script-path du VTXO après `exit_delta`).
    pub claim_input_vbytes: u64,
    /// Partie fixe de la transaction de claim : en-tête + une sortie P2TR.
    pub claim_fixed_vbytes: u64,
    /// Marge appliquée à la diffusion (CPFP), en pour-mille. Bark : 1,2.
    pub broadcast_margin_permille: u32,
    /// Seuil du plancher de sortie, en points de base (500 = 5 %).
    pub floor_threshold_bps: u32,
    /// Fenêtre d'alerte avant expiration, en blocs. Bark mainnet : 144.
    pub expiry_warning_blocks: u32,
    /// Blocs comptés par transaction de sortie restant à confirmer.
    pub blocks_per_exit_tx: u32,
    /// Marge de sécurité ajoutée au délai de sortie. Bark `vtxo_exit_margin` : 12.
    pub exit_safety_margin_blocks: u32,
    /// Seuil de poussière de la sortie de claim (P2TR : 330 sats).
    pub dust_limit_sats: u64,
}

impl Default for GaugeParams {
    fn default() -> Self {
        GaugeParams {
            default_exit_tx_vbytes: 200,
            cpfp_child_vbytes: 153,
            claim_input_vbytes: 84,
            claim_fixed_vbytes: 54,
            broadcast_margin_permille: 1200,
            floor_threshold_bps: 500,
            expiry_warning_blocks: 144,
            blocks_per_exit_tx: 1,
            exit_safety_margin_blocks: 12,
            dust_limit_sats: 330,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamsError {
    /// Un seuil de 0 rendrait le plancher infini.
    ZeroFloorThreshold,
    /// Un seuil au-delà de 100 % n'a pas de sens.
    FloorThresholdAbove100Percent,
    /// Une marge sous ×1 sous-estimerait volontairement le coût.
    MarginBelowOne,
}

impl std::fmt::Display for ParamsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ParamsError::ZeroFloorThreshold => write!(f, "floor_threshold_bps must be > 0"),
            ParamsError::FloorThresholdAbove100Percent => {
                write!(f, "floor_threshold_bps must be <= 10000")
            }
            ParamsError::MarginBelowOne => write!(f, "broadcast_margin_permille must be >= 1000"),
        }
    }
}

impl std::error::Error for ParamsError {}

impl GaugeParams {
    pub fn validate(&self) -> Result<(), ParamsError> {
        if self.floor_threshold_bps == 0 {
            return Err(ParamsError::ZeroFloorThreshold);
        }
        if self.floor_threshold_bps > 10_000 {
            return Err(ParamsError::FloorThresholdAbove100Percent);
        }
        if self.broadcast_margin_permille < 1000 {
            return Err(ParamsError::MarginBelowOne);
        }
        Ok(())
    }
}
