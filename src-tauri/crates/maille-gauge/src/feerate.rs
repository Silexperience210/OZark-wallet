use crate::{div_ceil_u128, sat_u64};

/// Feerate en satoshis par kilo-vbyte (entier, pas de flottant).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct FeeRate {
    sat_per_kvb: u64,
}

impl FeeRate {
    pub const ZERO: FeeRate = FeeRate { sat_per_kvb: 0 };

    pub const fn from_sat_per_kvb(sat_per_kvb: u64) -> Self {
        FeeRate { sat_per_kvb }
    }

    /// 1 sat/vB = 1000 sat/kvB ; saturé à `u64::MAX`.
    pub const fn from_sat_per_vb(sat_per_vb: u64) -> Self {
        FeeRate { sat_per_kvb: sat_per_vb.saturating_mul(1000) }
    }

    /// Conversion depuis le poids : `bitcoin::FeeRate::to_sat_per_kwu()` × 4 / 1000
    /// donne des sat/vB ; ici on accepte directement des sat/kWU (unité interne de
    /// rust-bitcoin). 1 sat/kWU = 4 sat/kvB.
    pub const fn from_sat_per_kwu(sat_per_kwu: u64) -> Self {
        FeeRate { sat_per_kvb: sat_per_kwu.saturating_mul(4) }
    }

    pub const fn sat_per_kvb(self) -> u64 {
        self.sat_per_kvb
    }

    /// Frais pour `vbytes`, arrondis au satoshi supérieur, saturés.
    pub fn fee_for_vbytes(self, vbytes: u64) -> u64 {
        sat_u64(div_ceil_u128(
            u128::from(self.sat_per_kvb) * u128::from(vbytes),
            1000,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding_is_upwards() {
        // 1,5 sat/vB × 3 vB = 4,5 sat → 5
        assert_eq!(FeeRate::from_sat_per_kvb(1500).fee_for_vbytes(3), 5);
        assert_eq!(FeeRate::from_sat_per_vb(2).fee_for_vbytes(100), 200);
        assert_eq!(FeeRate::ZERO.fee_for_vbytes(u64::MAX), 0);
    }

    #[test]
    fn saturates() {
        assert_eq!(FeeRate::from_sat_per_vb(u64::MAX).sat_per_kvb(), u64::MAX);
        assert_eq!(FeeRate::from_sat_per_kvb(u64::MAX).fee_for_vbytes(u64::MAX), u64::MAX);
        assert_eq!(FeeRate::from_sat_per_kwu(250).sat_per_kvb(), 1000);
    }
}
