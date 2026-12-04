//! Tauri commands exposing the bonding-curve marketplace to the frontend.
//!
//! The desk lives in [`WalletState::desk`]; mutating commands lock it, apply the
//! change, then persist a fresh snapshot. Timestamps are taken from the system
//! clock here so the pure engine in [`super::desk`] stays clock-free.
//!
//! Scope note: these commands drive the **accounting/pricing engine** and its
//! custodial ledger. Real fund movement (mint the Taproot asset on create, pay
//! the Lightning invoice on buy, `send_asset` on withdraw) is the tapd wiring
//! that lands in the next step — `token_id` here is an already-minted asset id.

use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tauri::{command, AppHandle, State};

use super::desk::{
    BuyPreview, Market, MarketSpec, MarketStatus, SellPreview, Side, Trade, Visibility,
};
use super::settle;
use super::store;
use crate::WalletState;

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Remote desk payments are frozen: the settlement protocol is broken end to end
/// (the desk listener never ran, the "preimage" sent as proof was the invoice,
/// remote sells created 0-sat invoices) and the buyer side paid an invoice
/// without checking it against the quote, accepting replies from any Nostr
/// sender. No sats move through the remote desk until a verified protocol exists.
pub(crate) const REMOTE_DESK_FROZEN: &str =
    "Le marché distant est désactivé dans cette version : son règlement Lightning \
     n'est pas vérifié (montant de la facture non contrôlé, expéditeur non authentifié, \
     preuve de paiement invalide). Aucun paiement n'a été envoyé.";

/// A withdrawal must send exactly what the ledger debits: the Taproot address
/// encodes both the asset and the amount, so both are checked against the
/// request before anything is sent.
fn check_withdraw_address(
    decoded_asset_id: &str,
    decoded_amount: u64,
    token_id: &str,
    amount: u64,
) -> Result<(), String> {
    if !decoded_asset_id.eq_ignore_ascii_case(token_id.trim()) {
        return Err(format!(
            "l'adresse Taproot porte sur un autre actif ({decoded_asset_id}) que ce marché \
             ({token_id}) : rien n'a été envoyé"
        ));
    }
    if decoded_amount != amount {
        return Err(format!(
            "l'adresse Taproot encode {decoded_amount} unités alors que le retrait demandé \
             est de {amount} : rien n'a été envoyé. Génère une adresse pour ce montant exact."
        ));
    }
    Ok(())
}

/// Build a token announcement (with a live snapshot) from a market.
pub(crate) fn announcement_of(m: &Market) -> super::nostr_client::TokenAnnouncement {
    super::nostr_client::TokenAnnouncement {
        asset_id: m.token_id.clone(),
        ticker: m.ticker.clone(),
        name: m.name.clone(),
        p0_num: m.params.p0_num,
        k_num: m.params.k_num,
        denom: m.params.denom,
        supply_cap: m.params.supply_cap,
        migration_sats: m.params.migration_sats,
        creator_fee_bp: m.creator_fee_bp,
        supply: m.supply,
        reserve_sats: m.reserve_sats,
        spot_price_msat: m.spot_price_msat().unwrap_or(0),
        status: match m.status {
            MarketStatus::Trading => "trading",
            MarketStatus::Paused => "paused",
            MarketStatus::Migrated => "migrated",
        }
        .to_string(),
    }
}

/// Build a public tape entry from an executed trade.
pub(crate) fn tape_entry(
    asset_id: &str,
    trader: &str,
    t: &Trade,
) -> super::nostr_client::TradeTapeEntry {
    super::nostr_client::TradeTapeEntry {
        asset_id: asset_id.to_string(),
        side: match t.side {
            Side::Buy => "buy",
            Side::Sell => "sell",
        }
        .to_string(),
        trader_pubkey: trader.to_string(),
        tokens: t.tokens,
        sats: t.sats,
        price_msat: t.price_msat,
        supply_after: t.supply_after,
        ts: t.ts,
    }
}

/// Fire-and-forget: publish the executed trade to the public tape and refresh
/// the token's announcement snapshot on the relays. No-op if the wallet is
/// locked; failures are logged, never surfaced to the trade result.
fn spawn_tape_publish(
    state: &State<'_, WalletState>,
    entry: super::nostr_client::TradeTapeEntry,
    ann: super::nostr_client::TokenAnnouncement,
) {
    let keys = match state.nostr.lock() {
        Ok(g) => g.as_ref().cloned(),
        Err(_) => None,
    };
    let Some(keys) = keys else {
        return;
    };
    tauri::async_runtime::spawn(async move {
        if let Err(e) = super::nostr_client::publish_trade(&keys, &entry).await {
            log::warn!("publish trade to tape failed: {e}");
        }
        if let Err(e) = super::nostr_client::publish_announcement(&keys, &ann).await {
            log::warn!("refresh announcement failed: {e}");
        }
    });
}

/// Lightweight projection of a market for list/detail views — omits the full
/// ledger and trade log the panel doesn't need.
#[derive(Serialize)]
pub struct MarketView {
    pub token_id: String,
    pub ticker: String,
    pub name: String,
    pub creator: String,
    pub visibility: Visibility,
    pub status: MarketStatus,
    pub supply: u64,
    pub reserve_sats: u64,
    pub withdrawn: u64,
    pub spot_price_msat: u64,
    pub progress_bp: u16,
    pub creator_fee_bp: u16,
    pub creator_fees_sats: u64,
    pub trade_count: usize,
    pub created_at: u64,
}

impl MarketView {
    fn of(m: &Market) -> Self {
        Self {
            token_id: m.token_id.clone(),
            ticker: m.ticker.clone(),
            name: m.name.clone(),
            creator: m.creator.clone(),
            visibility: m.visibility,
            status: m.status,
            supply: m.supply,
            reserve_sats: m.reserve_sats,
            withdrawn: m.withdrawn,
            spot_price_msat: m.spot_price_msat().unwrap_or(0),
            progress_bp: m.progress_bp(),
            creator_fee_bp: m.creator_fee_bp,
            creator_fees_sats: m.creator_fees_sats,
            trade_count: m.trades.len(),
            created_at: m.created_at,
        }
    }
}

/// One point on the price chart, derived from a trade.
#[derive(Serialize)]
pub struct PricePoint {
    pub ts: u64,
    pub price_msat: u64,
    pub side: Side,
    pub tokens: u64,
    pub sats: u64,
    pub supply_after: u64,
    pub trader_pubkey: String,
}

/// Register (list) a new market for an already-minted asset. `spec.seed_sats`
/// controls the optional creator seed (0 = fair launch).
#[command]
pub fn market_create(
    app_handle: AppHandle,
    state: State<'_, WalletState>,
    spec: MarketSpec,
) -> Result<(), String> {
    let dir = WalletState::data_dir(&app_handle)?;
    let mut desk = state.desk.lock().map_err(|e| e.to_string())?;
    desk.create_market(spec, now_secs())
        .map_err(|e| e.to_string())?;
    store::save(&dir, &desk)
}

/// All publicly listed markets (the marketplace feed).
#[command]
pub fn market_list(state: State<'_, WalletState>) -> Result<Vec<MarketView>, String> {
    let desk = state.desk.lock().map_err(|e| e.to_string())?;
    Ok(desk
        .public_markets()
        .into_iter()
        .map(MarketView::of)
        .collect())
}

/// A single market by token id.
#[command]
pub fn market_get(state: State<'_, WalletState>, token_id: String) -> Result<MarketView, String> {
    let desk = state.desk.lock().map_err(|e| e.to_string())?;
    let m = desk.market(&token_id).map_err(|e| e.to_string())?;
    Ok(MarketView::of(m))
}

/// The trade log projected to price points for charting.
#[command]
pub fn market_price_history(
    state: State<'_, WalletState>,
    token_id: String,
) -> Result<Vec<PricePoint>, String> {
    let desk = state.desk.lock().map_err(|e| e.to_string())?;
    let m = desk.market(&token_id).map_err(|e| e.to_string())?;
    Ok(m.trades
        .iter()
        .map(|t| PricePoint {
            ts: t.ts,
            price_msat: t.price_msat,
            side: t.side,
            tokens: t.tokens,
            sats: t.sats,
            supply_after: t.supply_after,
            trader_pubkey: t.user.clone(),
        })
        .collect())
}

/// Preview how many tokens `budget_sats` buys (fee included), without executing.
#[command]
pub fn market_quote_buy(
    state: State<'_, WalletState>,
    token_id: String,
    budget_sats: u64,
) -> Result<BuyPreview, String> {
    let desk = state.desk.lock().map_err(|e| e.to_string())?;
    desk.market(&token_id)
        .map_err(|e| e.to_string())?
        .preview_buy(budget_sats)
        .map_err(|e| e.to_string())
}

/// Preview the payout for selling `amount` tokens, without executing.
#[command]
pub fn market_quote_sell(
    state: State<'_, WalletState>,
    token_id: String,
    user: String,
    amount: u64,
) -> Result<SellPreview, String> {
    let desk = state.desk.lock().map_err(|e| e.to_string())?;
    desk.market(&token_id)
        .map_err(|e| e.to_string())?
        .preview_sell(&user, amount)
        .map_err(|e| e.to_string())
}

/// Execute a buy on the curve for `user`.
#[command]
pub fn market_buy(
    app_handle: AppHandle,
    state: State<'_, WalletState>,
    token_id: String,
    user: String,
    budget_sats: u64,
) -> Result<Trade, String> {
    let dir = WalletState::data_dir(&app_handle)?;
    let (trade, ann) = {
        let mut desk = state.desk.lock().map_err(|e| e.to_string())?;
        let trade = desk
            .buy(&token_id, &user, budget_sats, now_secs())
            .map_err(|e| e.to_string())?;
        store::save(&dir, &desk)?;
        let ann = announcement_of(desk.market(&token_id).map_err(|e| e.to_string())?);
        (trade, ann)
    };
    spawn_tape_publish(&state, tape_entry(&token_id, &user, &trade), ann);
    Ok(trade)
}

/// Execute a sell on the curve for `user`.
#[command]
pub fn market_sell(
    app_handle: AppHandle,
    state: State<'_, WalletState>,
    token_id: String,
    user: String,
    amount: u64,
) -> Result<Trade, String> {
    let dir = WalletState::data_dir(&app_handle)?;
    let (trade, ann) = {
        let mut desk = state.desk.lock().map_err(|e| e.to_string())?;
        let trade = desk
            .sell(&token_id, &user, amount, now_secs())
            .map_err(|e| e.to_string())?;
        store::save(&dir, &desk)?;
        let ann = announcement_of(desk.market(&token_id).map_err(|e| e.to_string())?);
        (trade, ann)
    };
    spawn_tape_publish(&state, tape_entry(&token_id, &user, &trade), ann);
    Ok(trade)
}

/// A user's token balance held via the desk.
#[command]
pub fn market_position(
    state: State<'_, WalletState>,
    token_id: String,
    user: String,
) -> Result<u64, String> {
    let desk = state.desk.lock().map_err(|e| e.to_string())?;
    let m = desk.market(&token_id).map_err(|e| e.to_string())?;
    Ok(m.balances.get(&user).copied().unwrap_or(0))
}

/// Creator control: pause or resume trading. A migrated market cannot be paused.
#[command]
pub fn market_set_paused(
    app_handle: AppHandle,
    state: State<'_, WalletState>,
    token_id: String,
    paused: bool,
) -> Result<(), String> {
    let dir = WalletState::data_dir(&app_handle)?;
    let mut desk = state.desk.lock().map_err(|e| e.to_string())?;
    {
        let m = desk
            .markets
            .get_mut(&token_id)
            .ok_or_else(|| "market not found".to_string())?;
        m.status = match (m.status, paused) {
            (MarketStatus::Migrated, _) => return Err("market already migrated".to_string()),
            (_, true) => MarketStatus::Paused,
            (_, false) => MarketStatus::Trading,
        };
    }
    store::save(&dir, &desk)
}

/// Withdraw `amount` tokens of a market's asset on-chain to `address` (a Taproot
/// Asset address that already encodes the asset and amount). The asset moves via
/// tapd `send_asset`; the custodial ledger is debited only **after** the send
/// succeeds. The tokens stay in circulation (counted as `withdrawn`), so supply
/// and reserve are untouched. Returns the anchor txid.
#[command]
pub async fn market_withdraw_asset(
    app_handle: AppHandle,
    state: State<'_, WalletState>,
    token_id: String,
    user: String,
    amount: u64,
    address: String,
    fee_rate_sat_vb: u32,
) -> Result<String, String> {
    if amount == 0 {
        return Err("amount must be > 0".to_string());
    }
    // Pre-check the custodial balance, then drop the (std) desk lock before any
    // await — never hold a std Mutex across an await point.
    {
        let desk = state.desk.lock().map_err(|e| e.to_string())?;
        let m = desk.market(&token_id).map_err(|e| e.to_string())?;
        if m.balances.get(&user).copied().unwrap_or(0) < amount {
            return Err("insufficient token balance".to_string());
        }
    }
    // Move the asset on-chain via tapd — only if the address encodes exactly the
    // asset and amount the ledger is about to debit (tapd sends what the address
    // encodes, whatever `amount` says).
    let txid = {
        let mut guard = state.taproot.lock().await;
        let client = guard.as_mut().ok_or("tapd not connected")?;
        let decoded = client.decode_addr(&address).await?;
        check_withdraw_address(&decoded.asset_id, decoded.amount, &token_id, amount)?;
        client
            .send_asset(&address, fee_rate_sat_vb)
            .await
            .map_err(|e| e.to_string())?
    };
    // Debit the ledger + record the withdrawn supply, then persist.
    let dir = WalletState::data_dir(&app_handle)?;
    {
        let mut desk = state.desk.lock().map_err(|e| e.to_string())?;
        desk.withdraw(&token_id, &user, amount)
            .map_err(|e| e.to_string())?;
        store::save(&dir, &desk)?;
    }
    Ok(txid)
}

/// The local trader's Nostr identity (pubkey hex + npub), derived from the seed
/// at unlock. This pubkey is the account id used across the marketplace.
#[command]
pub fn get_nostr_identity(
    state: State<'_, WalletState>,
) -> Result<super::identity::NostrIdentity, String> {
    let guard = state.nostr.lock().map_err(|e| e.to_string())?;
    let keys = guard.as_ref().ok_or("wallet locked")?;
    super::identity::identity(keys)
}

/// Read the local Nostr keypair out of state (clone), or fail if locked.
fn nostr_keys(state: &State<'_, WalletState>) -> Result<nostr::Keys, String> {
    let guard = state.nostr.lock().map_err(|e| e.to_string())?;
    guard.as_ref().ok_or("wallet locked".to_string()).cloned()
}

/// Publish (or refresh) a public market's announcement on the default relays so
/// other wallets can discover it. Includes a live price snapshot.
#[command]
pub async fn market_publish(
    state: State<'_, WalletState>,
    token_id: String,
) -> Result<String, String> {
    // Build the announcement under the std lock, then drop it before the await.
    let ann = {
        let desk = state.desk.lock().map_err(|e| e.to_string())?;
        announcement_of(desk.market(&token_id).map_err(|e| e.to_string())?)
    };
    let keys = nostr_keys(&state)?;
    super::nostr_client::publish_announcement(&keys, &ann).await
}

/// Discover public tokens announced on Nostr (remote markets run by other desks).
#[command]
pub async fn market_discover(
    state: State<'_, WalletState>,
) -> Result<Vec<super::nostr_client::DiscoveredToken>, String> {
    let keys = nostr_keys(&state)?;
    super::nostr_client::fetch_catalog(&keys).await
}

/// Fetch a token's public trade tape from Nostr, mapped to chart price points.
/// Works for any token (local or remote) by asset id.
#[command]
pub async fn market_remote_history(
    state: State<'_, WalletState>,
    asset_id: String,
) -> Result<Vec<PricePoint>, String> {
    let keys = nostr_keys(&state)?;
    let trades = super::nostr_client::fetch_trades(&keys, &asset_id).await?;
    Ok(trades
        .into_iter()
        .map(|t| PricePoint {
            ts: t.ts,
            price_msat: t.price_msat,
            side: if t.side == "sell" {
                Side::Sell
            } else {
                Side::Buy
            },
            tokens: t.tokens,
            sats: t.sats,
            supply_after: t.supply_after,
            trader_pubkey: t.trader_pubkey.clone(),
        })
        .collect())
}

/// Buyer side: ask a remote desk for a buy quote. Frozen (see [`REMOTE_DESK_FROZEN`]):
/// a quote could not be paid safely anyway.
#[command]
pub async fn market_remote_buy(
    _state: State<'_, WalletState>,
    _desk_pubkey: String,
    _asset_id: String,
    _budget_sats: u64,
) -> Result<(), String> {
    Err(REMOTE_DESK_FROZEN.to_string())
}

/// Buyer side: read the desk responses (invoices / fills / errors) sent to us.
/// Only messages from `desk_pubkey` are kept: anyone can DM our npub.
#[command]
pub async fn market_check_responses(
    state: State<'_, WalletState>,
    desk_pubkey: Option<String>,
) -> Result<Vec<settle::DeskResponse>, String> {
    let keys = nostr_keys(&state)?;
    let dms = super::nostr_client::receive_dms(&keys).await?;
    Ok(dms
        .into_iter()
        .filter(|(_id, sender, _content)| match &desk_pubkey {
            Some(desk) => sender.eq_ignore_ascii_case(desk),
            None => false,
        })
        .filter_map(|(_id, _sender, content)| serde_json::from_str(&content).ok())
        .collect())
}

/// Buyer side: pay the desk's invoice. Frozen (see [`REMOTE_DESK_FROZEN`]): it used
/// to pay whatever invoice a DM carried, without comparing its amount to the
/// quote, and sent the invoice itself as "preimage". Never pays anything.
#[command]
pub async fn market_pay_and_prove(
    _state: State<'_, WalletState>,
    _desk_pubkey: String,
    _order_id: String,
    _invoice: String,
) -> Result<String, String> {
    Err(REMOTE_DESK_FROZEN.to_string())
}

/// Seller side: sell a custodial balance back to a remote desk. Frozen (see
/// [`REMOTE_DESK_FROZEN`]): it created a 0-sat payout invoice that Bark refuses.
#[command]
pub async fn market_remote_sell(
    _state: State<'_, WalletState>,
    _desk_pubkey: String,
    _asset_id: String,
    _amount: u64,
) -> Result<(), String> {
    Err(REMOTE_DESK_FROZEN.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn withdraw_address_must_match_asset_and_amount() {
        let id = "ab".repeat(32);
        assert!(check_withdraw_address(&id, 10, &id, 10).is_ok());
        assert!(check_withdraw_address(&id.to_uppercase(), 10, &id, 10).is_ok());
        // Address for 1 000 000 units, ledger debit of 1: refused.
        let e = check_withdraw_address(&id, 1_000_000, &id, 1).unwrap_err();
        assert!(e.contains("1000000"), "{e}");
        // Other asset: refused.
        assert!(check_withdraw_address(&"cd".repeat(32), 10, &id, 10).is_err());
    }

    #[test]
    fn frozen_message_says_nothing_was_paid() {
        assert!(REMOTE_DESK_FROZEN.contains("Aucun paiement"));
    }
}
