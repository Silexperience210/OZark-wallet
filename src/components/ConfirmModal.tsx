import { useEffect, useState } from "react";
import { useI18n } from "../i18n/I18nContext";

/** One line of a send summary (destination, amount, fees, network…). */
export interface ConfirmDetail {
  label: string;
  value: string;
  /** Monospace and wrapped anywhere (addresses, invoices, ids). */
  mono?: boolean;
}

interface ConfirmModalProps {
  open: boolean;
  title: string;
  message: string;
  /** Summary lines shown between the message and the buttons. */
  details?: ConfirmDetail[];
  /** Highlighted warning (high fee, irreversible action…). */
  warning?: string;
  /** When set, a checkbox with this label must be ticked before confirming. */
  ackLabel?: string;
  confirmText?: string;
  confirmVariant?: "primary" | "danger";
  onConfirm: () => void;
  onCancel: () => void;
}

export function ConfirmModal({
  open,
  title,
  message,
  details,
  warning,
  ackLabel,
  confirmText,
  confirmVariant = "primary",
  onConfirm,
  onCancel,
}: ConfirmModalProps) {
  const { t } = useI18n();
  const [ack, setAck] = useState(false);
  useEffect(() => {
    if (open) setAck(false);
  }, [open, ackLabel]);

  if (!open) return null;
  const blocked = !!ackLabel && !ack;

  return (
    <div
      style={{
        position: "fixed",
        inset: 0,
        zIndex: 1000,
        display: "flex",
        alignItems: "center",
        justifyContent: "center",
        background: "rgba(0,0,0,0.7)",
        backdropFilter: "blur(4px)",
      }}
      onClick={onCancel}
      role="presentation"
    >
      <div
        style={{
          width: "100%",
          maxWidth: "420px",
          margin: "16px",
          padding: "24px",
          borderRadius: "16px",
          background: "var(--surface, #0b0f19)",
          border: "1px solid var(--border)",
        }}
        onClick={(e) => e.stopPropagation()}
        role="alertdialog"
        aria-modal="true"
        aria-labelledby="confirm-title"
        aria-describedby="confirm-message"
      >
        <h2 id="confirm-title" className="title-md" style={{ marginBottom: "12px" }}>
          {title}
        </h2>
        <p id="confirm-message" className="text-muted" style={{ marginBottom: details || warning ? "16px" : "24px", lineHeight: 1.5, whiteSpace: "pre-line" }}>
          {message}
        </p>
        {details && details.length > 0 && (
          <dl style={{ margin: "0 0 16px", display: "grid", gridTemplateColumns: "auto 1fr", gap: "6px 12px", fontSize: "13px" }}>
            {details.map((d) => (
              <div key={d.label} style={{ display: "contents" }}>
                <dt className="text-muted">{d.label}</dt>
                <dd
                  style={{
                    margin: 0,
                    textAlign: "right",
                    fontFamily: d.mono ? "var(--font-mono)" : undefined,
                    wordBreak: d.mono ? "break-all" : "normal",
                    fontSize: d.mono ? "12px" : undefined,
                  }}
                >
                  {d.value}
                </dd>
              </div>
            ))}
          </dl>
        )}
        {warning && (
          <div className="error" role="alert" style={{ marginBottom: "16px", whiteSpace: "pre-line" }}>
            {warning}
          </div>
        )}
        {ackLabel && (
          <label style={{ display: "flex", gap: "8px", alignItems: "flex-start", marginBottom: "20px", fontSize: "13px", cursor: "pointer" }}>
            <input type="checkbox" checked={ack} onChange={(e) => setAck(e.target.checked)} style={{ marginTop: "3px" }} />
            <span>{ackLabel}</span>
          </label>
        )}
        <div style={{ display: "flex", gap: "12px", justifyContent: "flex-end" }}>
          <button type="button" className="btn btn-ghost" onClick={onCancel}>
            {t("confirmCancel")}
          </button>
          <button
            type="button"
            className={confirmVariant === "danger" ? "btn btn-danger" : "btn btn-primary"}
            onClick={onConfirm}
            disabled={blocked}
          >
            {confirmText || t("confirm")}
          </button>
        </div>
      </div>
    </div>
  );
}
