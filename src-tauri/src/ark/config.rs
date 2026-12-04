use std::path::PathBuf;

use tauri::{AppHandle, Manager};

/// User-configurable ARK Service Provider settings.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ArkConfig {
    pub server_address: String,
    pub esplora_address: Option<String>,
    pub server_access_token: Option<String>,
    pub network: String,
    /// Optional bitcoind node used as Bark's chain source (and to sync the
    /// on-chain wallet for exit fee-bumping) instead of Esplora. Only used
    /// when `esplora_address` is empty. Not exposed in the UI: set it in
    /// `ark-config.json` (self-hosted node, regtest).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitcoind: Option<BitcoindConfig>,
}

/// bitcoind RPC access for Bark's chain source. Prefer `cookiefile`; a
/// `user`/`pass` pair is stored in clear in `ark-config.json`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BitcoindConfig {
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cookiefile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass: Option<String>,
}

impl BitcoindConfig {
    /// RPC authentication, cookie file first.
    pub fn auth(&self) -> Result<bitcoin_ext::rpc::Auth, String> {
        use bitcoin_ext::rpc::Auth;
        match (&self.cookiefile, &self.user, &self.pass) {
            (Some(c), _, _) => Ok(Auth::CookieFile(c.into())),
            (None, Some(u), Some(p)) => Ok(Auth::UserPass(u.clone(), p.clone())),
            _ => Err("bitcoind config needs a cookiefile or a user and pass".into()),
        }
    }
}

impl Default for ArkConfig {
    fn default() -> Self {
        Self::bitcoin_default()
    }
}

impl ArkConfig {
    /// Default Signet ASP used during early development.
    pub fn signet_default() -> Self {
        Self {
            server_address: "https://ark.signet.2nd.dev".into(),
            esplora_address: Some("https://esplora.signet.2nd.dev".into()),
            server_access_token: None,
            network: "signet".into(),
            bitcoind: None,
        }
    }

    /// Second's public Bitcoin mainnet ASP (launched 2026-06-09).
    pub fn bitcoin_default() -> Self {
        Self {
            server_address: "https://ark.second.tech".into(),
            esplora_address: Some("https://mempool.second.tech/api".into()),
            server_access_token: None,
            network: "bitcoin".into(),
            bitcoind: None,
        }
    }
}

fn config_path(app_handle: &AppHandle) -> Result<PathBuf, String> {
    app_handle
        .path()
        .app_local_data_dir()
        .map(|p| p.join("ark-config.json"))
        .map_err(|e| e.to_string())
}

/// Load saved ASP config, or return the Signet default if none exists.
pub fn load_ark_config(app_handle: &AppHandle) -> Result<ArkConfig, String> {
    let path = config_path(app_handle)?;
    if !path.exists() {
        return Ok(ArkConfig::default());
    }
    let json = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let config = serde_json::from_str(&json).map_err(|e| e.to_string())?;
    Ok(config)
}

/// Persist ASP config.
pub fn save_ark_config(app_handle: &AppHandle, config: &ArkConfig) -> Result<(), String> {
    let path = config_path(app_handle)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_string_pretty(config).map_err(|e| e.to_string())?;
    std::fs::write(&path, json).map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_mainnet() {
        let cfg = ArkConfig::default();
        assert_eq!(cfg.network, "bitcoin");
        assert_eq!(cfg.server_address, "https://ark.second.tech");
        assert_eq!(
            cfg.esplora_address,
            Some("https://mempool.second.tech/api".to_string())
        );
    }

    #[test]
    fn config_without_bitcoind_still_loads() {
        let json = r#"{"server_address":"https://ark.second.tech","esplora_address":null,
            "server_access_token":null,"network":"bitcoin"}"#;
        let cfg: ArkConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.bitcoind, None);
        assert!(!serde_json::to_string(&cfg).unwrap().contains("bitcoind"));
    }

    #[test]
    fn bitcoind_auth_prefers_cookie() {
        let mut b = BitcoindConfig {
            address: "http://127.0.0.1:18443".into(),
            cookiefile: Some("/tmp/.cookie".into()),
            user: Some("u".into()),
            pass: Some("p".into()),
        };
        assert!(matches!(
            b.auth().unwrap(),
            bitcoin_ext::rpc::Auth::CookieFile(_)
        ));
        b.cookiefile = None;
        assert!(matches!(
            b.auth().unwrap(),
            bitcoin_ext::rpc::Auth::UserPass(..)
        ));
        b.pass = None;
        assert!(b.auth().is_err());
    }

    #[test]
    fn bitcoin_default_uses_second_mainnet() {
        let cfg = ArkConfig::bitcoin_default();
        assert_eq!(cfg.network, "bitcoin");
        assert_eq!(cfg.server_address, "https://ark.second.tech");
        assert_eq!(
            cfg.esplora_address,
            Some("https://mempool.second.tech/api".to_string())
        );
    }
}
