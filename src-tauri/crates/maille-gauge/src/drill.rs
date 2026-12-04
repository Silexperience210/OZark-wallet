//! Exercice de sortie à blanc : interprétation pure de faits collectés par
//! l'intégration (via Bark) sur la chaîne pré-signée d'un VTXO. Rien n'est
//! diffusé ni signé ici ; la crate ne fait que juger et chiffrer.

use crate::classify::assess_vtxo;
use crate::{ChainContext, GaugeParams, ParamsError, VtxoAssessment, VtxoInput, VtxoOrigin};

/// Résultat de la validation de la chaîne contre sa transaction d'ancrage.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum AnchorCheck {
    /// Validation complète (signatures comprises) réussie.
    Valid,
    /// La transaction d'ancrage est introuvable on-chain.
    AnchorNotFound,
    /// La validation a échoué ; message d'erreur de la bibliothèque.
    Invalid(String),
    /// Validation non exécutée (hors ligne, erreur réseau…) ; raison.
    NotRun(String),
}

/// Faits collectés sur un VTXO pour l'exercice.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DrillFacts {
    pub vtxo_id: String,
    pub amount_sats: u64,
    pub expiry_height: u32,
    pub origin: VtxoOrigin,
    /// Profondeur annoncée (Bark : `Vtxo::exit_depth`).
    pub exit_depth: u16,
    /// Poids de chaque transaction reconstruite, dans l'ordre de diffusion
    /// (Bark : `Vtxo::transactions()` puis `tx.weight()`).
    pub chain_tx_weights_wu: Vec<u64>,
    /// Combien de ces transactions sont déjà confirmées, si connu.
    pub confirmed_txs: Option<u16>,
    pub has_all_witnesses: bool,
    pub is_standard: bool,
    /// `Some(false)` si au moins une transaction n'a pas d'ancre de frais ;
    /// `None` si non vérifié.
    pub all_txs_have_fee_anchor: Option<bool>,
    pub anchor_check: AnchorCheck,
    /// Solde on-chain confirmé disponible pour les CPFP, si connu.
    pub onchain_confirmed_sats: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum DrillIssue {
    ChainLengthMismatch { exit_depth: u16, txs_listed: usize },
    MissingWitnesses,
    NonStandard,
    MissingFeeAnchor,
    AnchorNotFound,
    ValidationFailed(String),
    ValidationNotRun(String),
    InsufficientOnchainFunds { needed_sats: u64, available_sats: u64 },
}

impl DrillIssue {
    /// Vrai si le problème touche la chaîne elle-même (et non son financement
    /// ou l'impossibilité de la vérifier).
    pub fn breaks_chain(&self) -> bool {
        !matches!(
            self,
            DrillIssue::InsufficientOnchainFunds { .. } | DrillIssue::ValidationNotRun(_)
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DrillReport {
    pub vtxo_id: String,
    /// Chaîne complète, standard et validée contre son ancrage.
    pub chain_verified: bool,
    /// `Some(true/false)` si le solde on-chain est connu, sinon `None`.
    pub fundable: Option<bool>,
    pub issues: Vec<DrillIssue>,
    /// Coût et état calculés avec les poids réels de la chaîne.
    pub assessment: VtxoAssessment,
}

/// Évalue les faits d'un exercice de sortie.
pub fn evaluate_drill(
    facts: &DrillFacts,
    ctx: &ChainContext,
    params: &GaugeParams,
) -> Result<DrillReport, ParamsError> {
    let mut issues = Vec::new();

    if facts.chain_tx_weights_wu.len() != usize::from(facts.exit_depth) {
        issues.push(DrillIssue::ChainLengthMismatch {
            exit_depth: facts.exit_depth,
            txs_listed: facts.chain_tx_weights_wu.len(),
        });
    }
    if !facts.has_all_witnesses {
        issues.push(DrillIssue::MissingWitnesses);
    }
    if !facts.is_standard {
        issues.push(DrillIssue::NonStandard);
    }
    if facts.all_txs_have_fee_anchor == Some(false) {
        issues.push(DrillIssue::MissingFeeAnchor);
    }
    match &facts.anchor_check {
        AnchorCheck::Valid => {}
        AnchorCheck::AnchorNotFound => issues.push(DrillIssue::AnchorNotFound),
        AnchorCheck::Invalid(e) => issues.push(DrillIssue::ValidationFailed(e.clone())),
        AnchorCheck::NotRun(e) => issues.push(DrillIssue::ValidationNotRun(e.clone())),
    }

    let total_wu = facts
        .chain_tx_weights_wu
        .iter()
        .fold(0u64, |acc, w| acc.saturating_add(*w));
    // On chiffre ce qui a réellement été reconstruit.
    let depth = u16::try_from(facts.chain_tx_weights_wu.len()).unwrap_or(u16::MAX);
    let unconfirmed = facts.confirmed_txs.map(|c| depth.saturating_sub(c));
    let input = VtxoInput {
        id: facts.vtxo_id.clone(),
        amount_sats: facts.amount_sats,
        expiry_height: facts.expiry_height,
        exit_depth: depth,
        exit_tx_weight_wu: Some(total_wu),
        unconfirmed_exit_txs: unconfirmed,
        origin: facts.origin,
    };
    let assessment = assess_vtxo(&input, ctx, params)?;

    let fundable = facts.onchain_confirmed_sats.map(|available| {
        let needed = assessment.cost.broadcast_fee_sats;
        if available < needed {
            issues.push(DrillIssue::InsufficientOnchainFunds {
                needed_sats: needed,
                available_sats: available,
            });
            false
        } else {
            true
        }
    });

    let chain_verified = matches!(facts.anchor_check, AnchorCheck::Valid)
        && !issues.iter().any(DrillIssue::breaks_chain);

    Ok(DrillReport {
        vtxo_id: facts.vtxo_id.clone(),
        chain_verified,
        fundable,
        issues,
        assessment,
    })
}
