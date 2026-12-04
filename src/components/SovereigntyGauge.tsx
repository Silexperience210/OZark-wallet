import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { motion } from "framer-motion";
import { ShieldCheck, RefreshCw, FlaskConical, ChevronDown, ChevronRight } from "lucide-react";
import { useI18n } from "../i18n/I18nContext";
import { fill } from "../i18n/strings";
import { fmtSats } from "../lib/sendSummary";
import {
  bpsToPercent,
  shortId,
  STATE_COLOR,
  STATE_ORDER,
  type DrillIssue,
  type DrillResult,
  type SovereigntyReport,
} from "../lib/sovereignty";

/** Sovereignty gauge + dry-run exit drill (spec-jauge.md §4–5). */
export function SovereigntyGauge({ reloadKey }: { reloadKey?: number }) {
  const { t } = useI18n();
  const [report, setReport] = useState<SovereigntyReport | null>(null);
  const [error, setError] = useState("");
  const [loading, setLoading] = useState(false);
  const [open, setOpen] = useState(false);
  const [drilling, setDrilling] = useState(false);
  const [drill, setDrill] = useState<DrillResult[] | null>(null);
  const [drillError, setDrillError] = useState("");

  async function load() {
    setLoading(true);
    setError("");
    try {
      setReport(await invoke<SovereigntyReport>("get_ark_sovereignty_command"));
    } catch (e) {
      setError(String(e));
    } finally {
      setLoading(false);
    }
  }

  useEffect(() => {
    load();
  }, [reloadKey]);

  async function runDrill(ids: string[] | null) {
    setDrilling(true);
    setDrillError("");
    setDrill(null);
    try {
      setDrill(await invoke<DrillResult[]>("run_ark_exit_drill_command", { vtxoIds: ids }));
    } catch (e) {
      setDrillError(String(e));
    } finally {
      setDrilling(false);
    }
  }

  function issueText(issue: DrillIssue): string {
    if (typeof issue === "string") return t(`gauge.issues.${issue}`);
    if ("ChainLengthMismatch" in issue)
      return fill(t("gauge.issues.ChainLengthMismatch"), {
        listed: issue.ChainLengthMismatch.txs_listed,
        depth: issue.ChainLengthMismatch.exit_depth,
      });
    if ("ValidationFailed" in issue) return fill(t("gauge.issues.ValidationFailed"), { msg: issue.ValidationFailed });
    if ("ValidationNotRun" in issue) return fill(t("gauge.issues.ValidationNotRun"), { msg: issue.ValidationNotRun });
    return fill(t("gauge.issues.InsufficientOnchainFunds"), {
      needed: fmtSats(issue.InsufficientOnchainFunds.needed_sats),
      have: fmtSats(issue.InsufficientOnchainFunds.available_sats),
    });
  }

  const g = report?.gauge;
  const total = g?.total_sats ?? 0;
  const exit = report?.wallet_exit;
  const fundingShort = report && exit ? report.onchain_confirmed_sats < exit.shown_broadcast_sats : false;

  return (
    <motion.div
      initial={{ opacity: 0 }}
      animate={{ opacity: 1 }}
      transition={{ delay: 0.05 }}
      className="glass-card"
      style={{ padding: "20px", marginBottom: "20px" }}
    >
      <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", marginBottom: 10 }}>
        <span className="text-secondary">
          <ShieldCheck size={16} style={{ verticalAlign: "middle", marginRight: 8 }} />
          {t("gauge.title")}
        </span>
        <button className="btn btn-ghost" style={{ fontSize: 13 }} disabled={loading} onClick={load}>
          <RefreshCw size={14} /> {t("gauge.refresh")}
        </button>
      </div>

      {error && (
        <div className="text-muted" style={{ fontSize: 13 }}>
          {t("gauge.loadError")} {error}
        </div>
      )}

      {report && g && (
        <>
          {total === 0 ? (
            <div className="text-muted" style={{ fontSize: 13 }}>{t("gauge.empty")}</div>
          ) : (
            <>
              <div style={{ fontSize: 22, fontWeight: 700, marginBottom: 4 }}>
                {fill(t("gauge.share"), { pct: bpsToPercent(g.sovereign_share_bps) })}
              </div>
              <div className="text-muted" style={{ fontSize: 12, marginBottom: 10 }}>{t("gauge.shareHint")}</div>
              <div
                role="img"
                aria-label={t("gauge.title")}
                style={{ display: "flex", height: 12, borderRadius: 6, overflow: "hidden", background: "rgba(255,255,255,0.06)", marginBottom: 8 }}
              >
                {STATE_ORDER.map((st) => {
                  const tally = g.by_state.find((b) => b.state === st);
                  if (!tally || tally.amount_sats === 0) return null;
                  return (
                    <div
                      key={st}
                      title={`${t(`gauge.states.${st}`)} · ${fmtSats(tally.amount_sats)}`}
                      style={{ width: `${(tally.amount_sats * 100) / total}%`, background: STATE_COLOR[st] }}
                    />
                  );
                })}
              </div>
              <div style={{ display: "flex", flexWrap: "wrap", gap: "4px 14px", fontSize: 12, marginBottom: 12 }}>
                {STATE_ORDER.map((st) => {
                  const tally = g.by_state.find((b) => b.state === st);
                  if (!tally || tally.count === 0) return null;
                  return (
                    <span key={st}>
                      <span style={{ display: "inline-block", width: 9, height: 9, borderRadius: 2, background: STATE_COLOR[st], marginRight: 5 }} />
                      {t(`gauge.states.${st}`)} : {fmtSats(tally.amount_sats)} ({tally.count})
                    </span>
                  );
                })}
              </div>
            </>
          )}

          {exit && total > 0 && (
            <div style={{ fontSize: 13, lineHeight: 1.6 }}>
              <div>
                {fill(t("gauge.exitCost"), { cost: fmtSats(exit.shown_total_sats), rate: report.broadcast_feerate_sat_vb })}
              </div>
              <div className="text-muted" style={{ fontSize: 12 }}>
                {fill(t("gauge.exitCompare"), {
                  local: fmtSats(exit.local_total_sats),
                  bark: exit.bark_total_sats === null ? t("gauge.barkUnavailable") : fmtSats(exit.bark_total_sats),
                })}
              </div>
              {exit.bark_far_below && <div style={{ color: "#f59e0b", fontSize: 12 }}>{t("gauge.barkFarBelow")}</div>}
              <div>{fill(t("gauge.floor"), { floor: fmtSats(report.wallet_exit_floor_sats) })}</div>
              <div>
                {fill(t("gauge.funding"), {
                  needed: fmtSats(exit.shown_broadcast_sats),
                  have: fmtSats(report.onchain_confirmed_sats),
                })}
              </div>
              {fundingShort && <div style={{ color: "#f59e0b", fontSize: 12 }}>{t("gauge.fundingShort")}</div>}
            </div>
          )}
          <div className="text-muted" style={{ fontSize: 11, marginTop: 6 }}>
            {fill(t("gauge.tip"), { tip: report.tip_height.toLocaleString() })}
            {report.vtxos_already_exiting > 0 && ` · ${fill(t("gauge.exiting"), { n: report.vtxos_already_exiting })}`}
          </div>

          {g.vtxos.length > 0 && (
            <>
              <div style={{ display: "flex", gap: 10, marginTop: 12, flexWrap: "wrap" }}>
                <button className="btn btn-secondary" style={{ fontSize: 13 }} disabled={drilling} onClick={() => runDrill(null)}>
                  {drilling ? <span className="spinner" /> : <FlaskConical size={14} />} {t("gauge.drillAll")}
                </button>
                <button className="btn btn-ghost" style={{ fontSize: 13 }} onClick={() => setOpen(!open)}>
                  {open ? <ChevronDown size={14} /> : <ChevronRight size={14} />} {t("gauge.details")}
                </button>
              </div>

              {open && (
                <div style={{ marginTop: 10, display: "grid", gap: 8 }}>
                  {g.vtxos.map((v) => (
                    <div key={v.id} style={{ padding: "8px 10px", borderRadius: 8, background: "rgba(255,255,255,0.03)", fontSize: 12 }}>
                      <div style={{ display: "flex", justifyContent: "space-between", gap: 8, alignItems: "center" }}>
                        <span style={{ fontFamily: "var(--font-mono)" }}>{shortId(v.id)}</span>
                        <span style={{ color: STATE_COLOR[v.state] }}>{t(`gauge.states.${v.state}`)}</span>
                      </div>
                      <div className="text-muted">
                        {fmtSats(v.amount_sats)} ·{" "}
                        {fill(t("gauge.costOf"), {
                          cost: fmtSats(v.cost.total_sats),
                          pct: bpsToPercent(v.cost_ratio_bps),
                        })}{" "}
                        · {fill(t("gauge.blocksLeft"), { n: v.blocks_to_expiry.toLocaleString() })}
                        {v.flags.pending_refresh && ` · ${t("gauge.outOfRound")}`}
                      </div>
                      <button className="btn btn-ghost" style={{ fontSize: 12, padding: "4px 8px", marginTop: 4 }} disabled={drilling} onClick={() => runDrill([v.id])}>
                        <FlaskConical size={12} /> {t("gauge.drillOne")}
                      </button>
                    </div>
                  ))}
                </div>
              )}
            </>
          )}
        </>
      )}

      {drilling && <div className="text-muted" style={{ fontSize: 13, marginTop: 10 }}>{t("gauge.drillRunning")}</div>}
      {drillError && <div className="error" style={{ marginTop: 10 }}>{drillError}</div>}
      {drill && (
        <div style={{ marginTop: 12, display: "grid", gap: 8 }}>
          <div className="text-muted" style={{ fontSize: 12 }}>{t("gauge.drillNothing")}</div>
          {drill.map((d) => {
            const notRun = d.report.issues.some((i) => typeof i === "object" && "ValidationNotRun" in i);
            const verdict = d.report.chain_verified
              ? t("gauge.drillVerified")
              : notRun
                ? t("gauge.drillUnverifiable")
                : t("gauge.drillBroken");
            return (
              <div key={d.report.vtxo_id} style={{ padding: "8px 10px", borderRadius: 8, background: "rgba(255,255,255,0.03)", fontSize: 12 }}>
                <div style={{ display: "flex", justifyContent: "space-between", gap: 8 }}>
                  <span style={{ fontFamily: "var(--font-mono)" }}>{shortId(d.report.vtxo_id)}</span>
                  <span style={{ color: d.report.chain_verified ? "#22c55e" : "#ef4444" }}>{verdict}</span>
                </div>
                <div>
                  {fill(t("gauge.drillCost"), {
                    shown: fmtSats(d.cost.shown_total_sats),
                    local: fmtSats(d.cost.local_total_sats),
                    bark: d.cost.bark_total_sats === null ? t("gauge.barkUnavailable") : fmtSats(d.cost.bark_total_sats),
                  })}
                </div>
                {d.report.fundable !== null && (
                  <div>
                    {fill(t("gauge.drillFunding"), {
                      state: d.report.fundable ? t("gauge.fundable") : t("gauge.notFundable"),
                    })}
                  </div>
                )}
                {d.report.issues.map((i, k) => (
                  <div key={k} style={{ color: "#f59e0b" }}>• {issueText(i)}</div>
                ))}
                <div className="text-muted" style={{ fontSize: 11 }}>
                  {fill(t("gauge.drillAt"), {
                    date: new Date(d.ran_at * 1000).toLocaleString(),
                    tip: d.tip_height.toLocaleString(),
                  })}
                </div>
              </div>
            );
          })}
        </div>
      )}
    </motion.div>
  );
}
