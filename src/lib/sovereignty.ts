// Types mirroring the Rust serde output of the sovereignty gauge and exit
// drill (src-tauri/src/ark/gauge.rs, crates/maille-gauge).

export type SovereigntyState = "Sovereign" | "PendingRefresh" | "BelowExitFloor" | "ExpiringSoon" | "Expired";

export interface ExitCost {
  txs_to_broadcast: number;
  broadcast_vbytes: number;
  broadcast_fee_sats: number;
  claim_vbytes: number;
  claim_fee_sats: number;
  total_sats: number;
}

export interface VtxoAssessment {
  id: string;
  amount_sats: number;
  state: SovereigntyState;
  flags: {
    pending_refresh: boolean;
    below_floor: boolean;
    unclaimable_dust: boolean;
    expiring_soon: boolean;
    exit_deadline_missed: boolean;
    expired: boolean;
  };
  cost: ExitCost;
  exit_floor_sats: number;
  cost_ratio_bps: number | null;
  blocks_to_expiry: number;
  blocks_needed_to_exit: number;
  net_recoverable_sats: number;
  recoverable_without_operator: boolean;
}

export interface CostComparison {
  local_broadcast_sats: number;
  local_claim_sats: number;
  local_total_sats: number;
  bark_broadcast_sats: number | null;
  bark_claim_sats: number | null;
  bark_total_sats: number | null;
  bark_error: string | null;
  shown_broadcast_sats: number;
  shown_total_sats: number;
  bark_far_below: boolean;
}

export interface SovereigntyReport {
  gauge: {
    vtxos: VtxoAssessment[];
    total_sats: number;
    sovereign_sats: number;
    sovereign_net_sats: number;
    sovereign_share_bps: number | null;
    by_state: { state: SovereigntyState; count: number; amount_sats: number }[];
  };
  tip_height: number;
  broadcast_feerate_sat_vb: number;
  claim_feerate_sat_vb: number;
  wallet_exit: CostComparison;
  wallet_exit_floor_sats: number;
  onchain_confirmed_sats: number;
  vtxos_already_exiting: number;
}

export type DrillIssue =
  | "MissingWitnesses"
  | "NonStandard"
  | "MissingFeeAnchor"
  | "AnchorNotFound"
  | { ChainLengthMismatch: { exit_depth: number; txs_listed: number } }
  | { ValidationFailed: string }
  | { ValidationNotRun: string }
  | { InsufficientOnchainFunds: { needed_sats: number; available_sats: number } };

export interface DrillResult {
  report: {
    vtxo_id: string;
    chain_verified: boolean;
    fundable: boolean | null;
    issues: DrillIssue[];
    assessment: VtxoAssessment;
  };
  cost: CostComparison;
  tip_height: number;
  ran_at: number;
  nothing_broadcast: boolean;
}

export const STATE_ORDER: SovereigntyState[] = ["Sovereign", "PendingRefresh", "BelowExitFloor", "ExpiringSoon", "Expired"];

export const STATE_COLOR: Record<SovereigntyState, string> = {
  Sovereign: "#22c55e",
  PendingRefresh: "#3b82f6",
  BelowExitFloor: "#f59e0b",
  ExpiringSoon: "#f97316",
  Expired: "#ef4444",
};

export function bpsToPercent(bps: number | null): string {
  return bps === null ? "—" : `${(bps / 100).toFixed(bps % 100 === 0 ? 0 : 1)} %`;
}

export function shortId(id: string): string {
  return id.length > 20 ? `${id.slice(0, 10)}…${id.slice(-6)}` : id;
}
