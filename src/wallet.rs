//! GRID wallet — thin client over the **on-chain** ledger.
//!
//! Burn is **not** implemented here. The blockchain (`chain.rs`) applies
//! protocol burns. Wallet only: init address, claim, send, receive, sync.
//!
//! `send` submits a signed `SignedArcSend` envelope to Genesis
//! (`POST /v1/transactions`). Genesis validates the signature, checks the
//! account nonce, mutates canonical state, and writes a Genesis-signed block.
//! The local chain is then synced from Genesis so the local view stays
//! consistent with canonical state.

use anyhow::{bail, Context, Result};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::address::{encode_payment_hex, is_valid_address, normalize_address};
use crate::arc_protocol::{send_signing_bytes, ArcSendIntent, SignedArcSend};
use crate::chain::{
    print_chain_banner, print_supply, ChainState, ChainTx, BURN_DEADLINE_DAYS, MAX_SUPPLY,
};
use crate::config::NodeConfig;
use crate::passkey::{
    load_operator_signing_key, operator_pubkey_hex, require_unlocked, sign_operator,
};

/// Re-export for CLI messaging.
pub const CLAIM_DEADLINE_DAYS: i64 = BURN_DEADLINE_DAYS;

const WALLET_META: &str = "wallet.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WalletMeta {
    pub version: u32,
    pub address: String,
    pub pubkey_hex: String,
    pub created_at: String,
}

fn meta_path(config_dir: &Path) -> PathBuf {
    config_dir.join(WALLET_META)
}

impl WalletMeta {
    pub fn load(config_dir: &Path) -> Result<Self> {
        let p = meta_path(config_dir);
        if !p.exists() {
            bail!("no wallet — run: grid wallet init");
        }
        Ok(serde_json::from_str(&std::fs::read_to_string(&p)?)?)
    }

    pub fn save(&self, config_dir: &Path) -> Result<()> {
        let p = meta_path(config_dir);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = p.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self)?)?;
        std::fs::rename(&tmp, &p)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }
}

pub async fn wallet_init(config_dir: &Path) -> Result<WalletMeta> {
    if meta_path(config_dir).exists() {
        bail!(
            "wallet already exists at {}",
            meta_path(config_dir).display()
        );
    }
    let dek = require_unlocked(config_dir, "create GRID wallet").await?;
    let _sk = load_operator_signing_key(config_dir, &dek)?;
    let pubkey_hex = operator_pubkey_hex(config_dir)?;
    let address = encode_payment_hex(&pubkey_hex)?;
    let meta = WalletMeta {
        version: 1,
        address: address.clone(),
        pubkey_hex,
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    meta.save(config_dir)?;
    // ensure chain file exists
    let mut chain = ChainState::load(config_dir)?;
    let _ = chain.apply_protocol_burns();
    chain.save(config_dir)?;
    Ok(meta)
}

/// Run chain protocol burns (blockchain only).
pub fn chain_burn_tick(config_dir: &Path) -> Result<(f64, usize)> {
    let mut chain = ChainState::load(config_dir)?;
    let r = chain.apply_protocol_burns();
    chain.save(config_dir)?;
    Ok(r)
}

pub async fn claim_to_wallet(config_dir: &Path, amount_limit: Option<f64>) -> Result<f64> {
    let dek = require_unlocked(config_dir, "claim on-chain").await?;
    let meta = WalletMeta::load(config_dir)?;
    let mut chain = ChainState::load(config_dir)?;
    // protocol burns first (chain)
    let _ = chain.apply_protocol_burns();

    let msg = format!(
        "GRID-CLAIM-v1\n{}\n{}",
        meta.address,
        chrono::Utc::now().to_rfc3339()
    );
    let sig = sign_operator(config_dir, &dek, msg.as_bytes())?;
    let claimed = chain.claim_to_address(&meta.address, amount_limit, None, Some(sig))?;
    chain.save(config_dir)?;
    Ok(claimed)
}

pub struct SendResult {
    pub tx: ChainTx,
    pub height: u64,
    pub block_hash: String,
    pub next_nonce: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WalletSync {
    pub balance: f64,
    pub next_nonce: u64,
    pub chain_id: Option<String>,
    pub height: u64,
    pub tip_hash: String,
}

pub fn resolve_genesis_url(override_url: Option<&str>) -> String {
    if let Some(url) = override_url {
        return url.trim_end_matches('/').to_string();
    }
    if let Ok(env_url) = std::env::var("GRID_GENESIS") {
        if !env_url.is_empty() {
            return env_url.trim_end_matches('/').to_string();
        }
    }
    crate::genesis::CANONICAL_TRUTH_URL
        .trim_end_matches('/')
        .to_string()
}

fn genesis_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .expect("reqwest client")
}

pub async fn send(
    config_dir: &Path,
    to_raw: &str,
    amount: f64,
    memo: Option<String>,
    genesis_override: Option<&str>,
) -> Result<SendResult> {
    if amount <= 0.0 || !amount.is_finite() {
        bail!("amount must be positive");
    }
    let dek = require_unlocked(config_dir, "send on-chain").await?;
    let meta = WalletMeta::load(config_dir)?;
    let to = normalize_address(to_raw)?;
    let genesis_url = resolve_genesis_url(genesis_override);
    let client = genesis_client();

    let health: serde_json::Value = client
        .get(format!("{genesis_url}/health"))
        .send()
        .await
        .context("failed to reach Genesis")?
        .error_for_status()
        .context("Genesis health check failed")?
        .json()
        .await
        .context("failed to parse Genesis health response")?;
    let chain_id = health["chain"]["id"]
        .as_str()
        .context("Genesis returned no chain id — is the chain initialized?")?
        .to_string();

    let nonce_body: serde_json::Value = client
        .get(format!("{genesis_url}/v1/wallet/{}/nonce", meta.address))
        .send()
        .await
        .context("failed to fetch nonce from Genesis")?
        .error_for_status()
        .context("Genesis nonce request failed")?
        .json()
        .await
        .context("failed to parse nonce response")?;
    let nonce = nonce_body["nextNonce"]
        .as_u64()
        .context("Genesis returned no nonce")?;

    let amount_str = format!("{:.12}", amount);
    let expires_at = chrono::Utc::now().timestamp() + 300;
    let intent = ArcSendIntent {
        version: 1,
        chain_id: chain_id.clone(),
        from: meta.address.clone(),
        to: to.clone(),
        amount: amount_str,
        memo: memo.clone().unwrap_or_default(),
        nonce,
        expires_at,
    };

    let signing_bytes = send_signing_bytes(&intent)?;
    let signature = sign_operator(config_dir, &dek, &signing_bytes)?;

    let envelope = SignedArcSend {
        intent,
        public_key: meta.pubkey_hex.clone(),
        signature,
    };

    let tx_resp = client
        .post(format!("{genesis_url}/v1/transactions"))
        .json(&envelope)
        .send()
        .await
        .context("failed to submit transaction to Genesis")?;

    let status = tx_resp.status();
    let tx_body: serde_json::Value = if status.is_success() {
        tx_resp.json().await.context("failed to parse Genesis response")?
    } else {
        let body: serde_json::Value = tx_resp.json().await.unwrap_or_default();
        let error = body["error"].as_str().unwrap_or("unknown error");
        bail!("Genesis rejected transaction (HTTP {status}): {error}");
    };

    let tx: ChainTx = serde_json::from_value(tx_body["transaction"].clone())
        .context("failed to parse transaction from Genesis response")?;
    let height = tx_body["height"].as_u64().unwrap_or(0);
    let block_hash = tx_body["blockHash"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let next_nonce = tx_body["nextNonce"].as_u64().unwrap_or(nonce);

    sync_wallet(config_dir, Some(&genesis_url)).await?;

    Ok(SendResult {
        tx,
        height,
        block_hash,
        next_nonce,
    })
}

pub async fn receive_tx(
    config_dir: &Path,
    tx: ChainTx,
    from_pubkey_hex: &str,
    genesis_override: Option<&str>,
) -> Result<()> {
    if tx.kind != "send" && tx.kind != "receive" {
        bail!("expected send/receive tx");
    }
    let meta = WalletMeta::load(config_dir)?;
    let to = tx.to.as_deref().context("missing to")?.to_string();
    let to = normalize_address(&to)?;
    if to != meta.address {
        bail!("tx not for this wallet");
    }

    let _sig_hex = tx
        .signature
        .as_deref()
        .context("missing signature — cannot verify unsigned transaction")?;
    let from = tx
        .from
        .as_deref()
        .context("missing from address — cannot verify")?;

    let verified_locally = verify_send_signature(from, &to, &tx, from_pubkey_hex);

    let genesis_url = resolve_genesis_url(genesis_override);
    let client = genesis_client();
    let wallet_resp = client
        .get(format!("{genesis_url}/v1/wallet/{}", meta.address))
        .send()
        .await
        .context("failed to reach Genesis for tx confirmation")?;

    let wallet_status = wallet_resp.status();
    let wallet_info: serde_json::Value = if wallet_status.is_success() {
        wallet_resp
            .json()
            .await
            .context("failed to parse Genesis wallet response")?
    } else {
        if verified_locally.is_ok() {
            eprintln!("[warn] Genesis unreachable ({wallet_status}) — accepting tx on local signature verification only");
            let mut chain = ChainState::load(config_dir)?;
            chain.credit_receive(&to, tx.amount, &tx.id, tx.from, tx.memo, tx.signature)?;
            chain.save(config_dir)?;
            return Ok(());
        }
        bail!("Genesis wallet lookup failed (HTTP {wallet_status}) and local signature verification failed — cannot accept tx");
    };

    let activity = wallet_info["activity"]
        .as_array()
        .context("no activity array from Genesis")?;
    let found = activity
        .iter()
        .any(|a| a["id"].as_str() == Some(tx.id.as_str()));
    if !found {
        bail!(
            "transaction {} not found on Genesis — it was not committed to the canonical chain",
            tx.id
        );
    }

    if verified_locally.is_err() {
        eprintln!("[info] local GRID-SEND-v1 signature verification failed — tx confirmed on Genesis (ARK-SEND-v1 verified by authority)");
    }

    let mut chain = ChainState::load(config_dir)?;
    chain.credit_receive(&to, tx.amount, &tx.id, tx.from, tx.memo, tx.signature)?;
    chain.save(config_dir)?;
    Ok(())
}

fn verify_send_signature(from: &str, to: &str, tx: &ChainTx, from_pubkey_hex: &str) -> Result<()> {
    let msg = format!(
        "GRID-SEND-v1\n{}\n{}\n{:.12}\n{}\n{}",
        from,
        to,
        tx.amount,
        tx.at,
        tx.memo.clone().unwrap_or_default()
    );
    let pk_bytes = hex::decode(from_pubkey_hex)?;
    let vk = VerifyingKey::from_bytes(
        pk_bytes
            .as_slice()
            .try_into()
            .map_err(|_| anyhow::anyhow!("pubkey must be 32 bytes"))?,
    )?;
    let sig_b = hex::decode(tx.signature.as_deref().unwrap_or(""))?;
    let sig = Signature::from_bytes(
        sig_b
            .as_slice()
            .try_into()
            .map_err(|_| anyhow::anyhow!("signature must be 64 bytes"))?,
    );
    vk.verify(msg.as_bytes(), &sig)
        .map_err(|_| anyhow::anyhow!("invalid signature"))?;
    Ok(())
}

pub async fn sync_wallet(config_dir: &Path, genesis_override: Option<&str>) -> Result<WalletSync> {
    let meta = WalletMeta::load(config_dir)?;
    let genesis_url = resolve_genesis_url(genesis_override);
    let client = genesis_client();

    let resp = client
        .get(format!("{genesis_url}/v1/wallet/{}", meta.address))
        .send()
        .await
        .context("failed to reach Genesis")?
        .error_for_status()
        .context("Genesis wallet lookup failed")?;
    let info: serde_json::Value = resp.json().await.context("failed to parse response")?;

    let balance = info["balance"].as_f64().unwrap_or(0.0);
    let next_nonce = info["nextNonce"].as_u64().unwrap_or(0);
    let chain_id = info["chainId"].as_str().map(|s| s.to_string());
    let height = info["height"].as_u64().unwrap_or(0);
    let tip_hash = info["tipHash"].as_str().unwrap_or("").to_string();

    let mut chain = ChainState::load(config_dir)?;
    let addr = normalize_address(&meta.address)?;
    chain.accounts.insert(addr.clone(), balance);
    if next_nonce > 0 {
        chain.account_nonces.insert(addr, next_nonce - 1);
    }

    if let Some(activity) = info["activity"].as_array() {
        for tx_val in activity {
            if let Ok(tx) = serde_json::from_value::<ChainTx>(tx_val.clone()) {
                if !chain.txs.iter().any(|t| t.id == tx.id) {
                    chain.txs.push(tx);
                }
            }
        }
    }

    let _ = chain.apply_protocol_burns();
    chain.save(config_dir)?;

    Ok(WalletSync {
        balance,
        next_nonce,
        chain_id,
        height,
        tip_hash,
    })
}

pub fn print_burn_banner() {
    print_chain_banner();
}

pub fn print_status(config_dir: &Path) -> Result<()> {
    // Protocol burns run on the chain when status is viewed (advances chain time rules).
    let mut chain = ChainState::load(config_dir)?;
    let (burned, lots) = chain.apply_protocol_burns();
    chain.save(config_dir)?;

    print_chain_banner();
    print_supply(&chain);
    {
        use crate::chain::{format_bytes, ChainFileStats};
        let st = ChainFileStats::collect(config_dir);
        if st.exists {
            println!(
                "  blockchain size: {} ({} bytes) · txs={} · accounts={}",
                format_bytes(st.bytes),
                st.bytes,
                st.txs,
                st.accounts
            );
        } else {
            println!("  blockchain size: 0 B (chain.json not created yet)");
        }
    }
    if burned > 0.0 {
        println!("  protocol burn applied: {burned:.6} GRID ({lots} lot(s))");
    }
    println!();
    println!("  ★ Prefer exit to BTC / other crypto / fiat — do not park forever.");
    println!();

    match WalletMeta::load(config_dir) {
        Ok(m) => {
            println!("Wallet (key material only — balances live on-chain)");
            println!("  address:  {}", m.address);
            println!(
                "  balance:  {:.6} GRID (on-chain)",
                chain.balance(&m.address)
            );
        }
        Err(_) => {
            println!("Wallet not initialized — grid wallet init");
            if let Ok(pk) = operator_pubkey_hex(config_dir) {
                if let Ok(a) = encode_payment_hex(&pk) {
                    println!("  preview:  {a}");
                }
            }
        }
    }

    let path = NodeConfig::path_in(config_dir);
    if path.exists() {
        if let Ok(c) = NodeConfig::load(&path) {
            println!("  node tag: {}", c.node_id);
        }
    }

    let pending = chain.summarize_unclaimed();
    if pending.is_empty() {
        println!();
        println!("  No unclaimed on-chain mint.");
    } else {
        println!();
        println!("Unclaimed mint ON-CHAIN (protocol burns after {BURN_DEADLINE_DAYS}d):");
        for p in &pending {
            let warn = if p.expired_amount > 0.0 {
                " ⚠ PAST DEADLINE — burn on next chain tick"
            } else if p.days_left_min <= 30 {
                " ⚠ claim soon"
            } else {
                ""
            };
            println!(
                "  · node={}  amount={:.6}  jobs={}  days_left≈{}{warn}",
                p.node_id,
                p.amount,
                p.job_count,
                p.days_left_min.max(0)
            );
        }
        println!("  → grid wallet claim   # move unclaimed → your grid0 (on-chain)");
    }

    println!();
    println!("Commands: init | address | claim | send | receive | sync | history | burn-check");
    println!("Burn is chain protocol only — there is no wallet/node burn action.");
    println!("Hard cap: {MAX_SUPPLY:.0} GRID");
    Ok(())
}

pub fn print_history(config_dir: &Path, limit: usize) -> Result<()> {
    let chain = ChainState::load(config_dir)?;
    let n = chain.txs.len().saturating_sub(limit);
    for tx in chain.txs.iter().skip(n).rev() {
        println!(
            "{}  {:8}  {:>12.6}  {} → {}  {}",
            &tx.at[..19.min(tx.at.len())],
            tx.kind,
            tx.amount,
            tx.from.as_deref().unwrap_or("-"),
            tx.to.as_deref().unwrap_or("-"),
            tx.memo.as_deref().unwrap_or(""),
        );
    }
    Ok(())
}

/// CLI helper: dry-run or apply protocol burns on chain.
pub fn burn_check(config_dir: &Path, dry_run: bool) -> Result<(f64, usize)> {
    let mut chain = ChainState::load(config_dir)?;
    let pending = chain.summarize_unclaimed();
    let expired: f64 = pending.iter().map(|p| p.expired_amount).sum();
    println!(
        "On-chain unclaimed: {:.6} GRID",
        pending.iter().map(|p| p.amount).sum::<f64>()
    );
    println!("Past protocol deadline: {expired:.6} GRID");
    print_supply(&chain);
    if dry_run {
        println!("(dry-run — chain not written)");
        return Ok((expired, 0));
    }
    let r = chain.apply_protocol_burns();
    chain.save(config_dir)?;
    println!("✓ chain protocol burn: {:.6} GRID ({} lot(s))", r.0, r.1);
    print_supply(&chain);
    Ok(r)
}

// re-exports used by main
pub use crate::chain::ChainTx as WalletTx;

pub fn pending_mint(
    config_dir: &Path,
    _wallet: Option<&WalletMeta>,
) -> Result<Vec<crate::chain::UnclaimedSummary>> {
    let chain = ChainState::load(config_dir)?;
    Ok(chain.summarize_unclaimed())
}

// compatibility shims removed burn_from_wallet / burn_expired from wallet

pub fn is_valid_grid_address(a: &str) -> bool {
    is_valid_address(a)
}

// ─── coordinator-verified sync to Genesis ──────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncLot {
    pub job_id: String,
    pub node_id: String,
    pub amount: f64,
    pub claimed: bool,
}

/// Collect all mining-reward lots from the local chain for Genesis sync.
/// Unclaimed lots → claimed=false (Genesis will add as unclaimed).
/// Settled/claimed lots → claimed=true (Genesis will credit to wallet directly).
pub fn collect_sync_lots(config_dir: &Path) -> Result<Vec<SyncLot>> {
    let chain = ChainState::load(config_dir)?;
    let mut lots = Vec::new();
    let mut seen = std::collections::HashSet::new();

    // Unclaimed lots (not yet claimed)
    for lot in &chain.unclaimed {
        if seen.insert(lot.job_id.clone()) {
            lots.push(SyncLot {
                job_id: lot.job_id.clone(),
                node_id: lot.node_id.clone(),
                amount: lot.amount,
                claimed: false,
            });
        }
    }

    // Claimed lots (from mint txs where job_id is settled)
    for tx in &chain.txs {
        if tx.kind != "mint" {
            continue;
        }
        let job_id = tx
            .memo
            .as_ref()
            .and_then(|m| m.strip_prefix("job ").map(|s| s.to_string()));
        let node_id = tx
            .to
            .as_ref()
            .and_then(|t| t.strip_prefix("unclaimed:").map(|s| s.to_string()));
        if let (Some(job_id), Some(node_id)) = (job_id, node_id) {
            if chain.settled_jobs.contains_key(&job_id)
                && !chain.unclaimed.iter().any(|l| l.job_id == job_id)
                && seen.insert(job_id.clone())
            {
                lots.push(SyncLot {
                    job_id,
                    node_id,
                    amount: tx.amount,
                    claimed: true,
                });
            }
        }
    }

    Ok(lots)
}

pub struct SyncResult {
    pub imported: u64,
    pub credited: f64,
    pub verified: usize,
    pub rejected: usize,
    pub rejected_lots: serde_json::Value,
    pub height: u64,
    pub block_hash: String,
    pub balance: f64,
}

/// Submit local mining rewards to Genesis for coordinator-verified credit.
/// Genesis calls the coordinator for each lot to verify it was real work.
/// Only verified lots are credited — cheaters with fake local chains get nothing.
pub async fn sync_to_genesis(
    config_dir: &Path,
    genesis_override: Option<&str>,
) -> Result<SyncResult> {
    let dek = require_unlocked(config_dir, "sync to Genesis").await?;
    let meta = WalletMeta::load(config_dir)?;
    let lots = collect_sync_lots(config_dir)?;

    if lots.is_empty() {
        bail!("no mining rewards found in local chain to sync");
    }

    // Sign the lot list with the wallet key.
    let mut msg = format!("GRID-IMPORT-v1\n{}\n{}\n", meta.address, lots.len());
    for lot in &lots {
        msg.push_str(&format!(
            "{}|{}|{:.12}|{}\n",
            lot.job_id, lot.node_id, lot.amount, lot.claimed
        ));
    }
    let signature = sign_operator(config_dir, &dek, msg.as_bytes())?;

    let body = serde_json::json!({
        "address": meta.address,
        "publicKey": meta.pubkey_hex,
        "signature": signature,
        "lots": lots,
    });

    let genesis_url = resolve_genesis_url(genesis_override);
    let client = genesis_client();

    let resp = client
        .post(format!("{genesis_url}/v1/admin/import-rewards"))
        .json(&body)
        .send()
        .await
        .context("failed to submit import request to Genesis")?;

    let status = resp.status();
    let body: serde_json::Value = if status.is_success() {
        resp.json().await.context("failed to parse Genesis response")?
    } else {
        let err: serde_json::Value = resp.json().await.unwrap_or_default();
        let error = err["error"].as_str().unwrap_or("unknown error");
        bail!("Genesis rejected import (HTTP {status}): {error}");
    };

    // Sync the updated balance back to the local chain.
    sync_wallet(config_dir, Some(&genesis_url)).await?;

    Ok(SyncResult {
        imported: body["imported"].as_u64().unwrap_or(0),
        credited: body["credited"].as_f64().unwrap_or(0.0),
        verified: body["verified"].as_u64().unwrap_or(0) as usize,
        rejected: body["rejected"].as_u64().unwrap_or(0) as usize,
        rejected_lots: body["rejectedLots"].clone(),
        height: body["height"].as_u64().unwrap_or(0),
        block_hash: body["blockHash"].as_str().unwrap_or("").to_string(),
        balance: body["balance"].as_f64().unwrap_or(0.0),
    })
}
