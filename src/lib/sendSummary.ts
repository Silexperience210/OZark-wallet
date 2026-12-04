// Helpers shared by the send summaries (ConfirmModal details).

export function fmtSats(n: number): string {
  return `${n.toLocaleString()} sat`;
}

function normNetwork(n: string): string {
  if (n === "mainnet") return "bitcoin";
  if (n === "testnet4") return "testnet";
  return n;
}

/** Translated label of a network name as Bitcoin/BDK/Bark print it. */
export function networkLabel(t: (key: string) => string, n: string): string {
  const key = `network.${normNetwork(n)}`;
  const label = t(key);
  return label === key ? n : label;
}

/** Same network, whatever spelling ("bitcoin" vs "mainnet"). */
export function sameNetwork(a: string, b: string): boolean {
  return normNetwork(a) === normNetwork(b);
}

/** Client-side bounds for fee rates the backend does not cap itself (tapd,
 * gateway). Same values as the on-chain policy in onchain/wallet.rs. */
export const MAX_FEE_RATE_SAT_VB = 1000;
export const HIGH_FEE_RATE_SAT_VB = 200;
