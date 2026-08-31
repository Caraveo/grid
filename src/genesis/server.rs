//! Genesis HTTP server — read-only truth. No remote ban endpoint.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use tokio::sync::Mutex;
use tower_http::cors::CorsLayer;

use crate::address::encode_payment_hex;
use crate::arc_protocol::{validate_signed_send, SignedArcSend};
use crate::blockchain::{block_hash, ChainReplica};
use crate::chain::ChainState;
use crate::exchange::{ExchangeStateV1, SignedExchangeIntent};

use ed25519_dalek::{Signature, Verifier, VerifyingKey};

use super::keys::GenesisKeys;
use super::store::GenesisStore;
use super::truth::TrackedPeer;

/// Server always re-opens store from disk so CLI track/ban is visible immediately.
struct App {
    config_dir: PathBuf,
    keys: GenesisKeys,
    transition_lock: Mutex<()>,
    coordinator_url: String,
}

fn open_store(app: &App) -> Result<GenesisStore, StatusCode> {
    GenesisStore::open_with_keys(&app.config_dir, app.keys.clone())
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

pub async fn run_genesis_server(config_dir: PathBuf, bind: &str, keys: GenesisKeys) -> Result<()> {
    let store = GenesisStore::open_with_keys(&config_dir, keys.clone())?;
    let pubkey = store.keys().public_hex();
    let epoch = store.epoch();

    let coordinator_url = std::env::var("GRID_COORDINATOR_URL")
        .unwrap_or_else(|_| "https://coordinator.grid-compute.com".to_string());

    let app_state = Arc::new(App {
        config_dir: config_dir.clone(),
        keys,
        transition_lock: Mutex::new(()),
        coordinator_url,
    });

    let app = Router::new()
        .route("/health", get(health))
        .route("/v1/pubkey", get(pubkey_handler))
        .route("/v1/truth", get(truth_handler))
        .route("/v1/chain", get(chain_handler))
        .route("/v1/wallet/:address", get(wallet_handler))
        .route("/v1/wallet/:address/nonce", get(wallet_nonce_handler))
        .route("/v1/transactions", post(transaction_handler))
        .route("/v1/exchange/status", get(exchange_status_handler))
        .route(
            "/v1/exchange/accounts/:account_id",
            get(exchange_account_handler),
        )
        .route(
            "/v1/exchange/transitions",
            post(exchange_transition_handler),
        )
        // Announce is a *request to be noticed* — does NOT auto-track or ban.
        // Genesis operator still must `grid genesis track` locally.
        .route("/v1/announce", post(announce_handler))
        .route("/v1/admin/import-rewards", post(import_rewards_handler))
        // ARK is native-only. The browser origin remains limited to the public
        // GRID site for operational diagnostics; native clients send no Origin.
        .layer(
            CorsLayer::new()
                .allow_origin(HeaderValue::from_static("https://grid-compute.com"))
                .allow_methods([Method::GET, Method::POST])
                .allow_headers([header::CONTENT_TYPE]),
        )
        // Import-rewards can carry hundreds of lots; allow up to 1 MiB.
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .with_state(app_state);

    let addr: SocketAddr = bind.parse()?;
    println!("GRID GENESIS authority (Phase 0)");
    println!("  bind     http://{addr}");
    println!("  pubkey   {pubkey}");
    println!("  epoch    {epoch}");
    println!("  scope    track peers + ban peers ONLY");
    println!("  security secret key never leaves this host; no remote ban API");
    println!();
    println!("  GET  /v1/truth   signed snapshot (reloads from disk each request)");
    println!("  GET  /v1/pubkey  genesis public key");
    println!("  GET  /v1/wallet/:address  public balance + activity");
    println!("  GET  /v1/wallet/:address/nonce  next anti-replay nonce");
    println!("  POST /v1/admin/import-rewards  coordinator-verified local chain sync");
    println!("  POST /v1/transactions  verify + commit signed ARK transfer");
    println!("  GET  /v1/exchange/status  authoritative exchange state summary");
    println!("  POST /v1/exchange/transitions  verify + commit exchange transition");
    println!("  POST /v1/announce  peer self-report (not trusted for bans)");
    println!();

    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

async fn exchange_status_handler(
    State(app): State<Arc<App>>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let replica =
        ChainReplica::load(&app.config_dir).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let state = match &replica {
        Some(chain) => chain
            .exchange_state()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
        None => ExchangeStateV1::default(),
    };
    Ok(Json(serde_json::json!({
        "version": state.version,
        "sequence": state.sequence,
        "stateRoot": state.state_root().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
        "accounts": state.balances.len(),
        "openOrders": state.orders.values().filter(|order| order.status == "open").count(),
        "chainHeight": replica.as_ref().map(|chain| chain.tip().height),
        "assets": ["CHIP", "GRID", "BTC", "ETH", "SOL", "USDC"],
        "chipsPerGrid": crate::chain::CHIPS_PER_GRID.to_string(),
    })))
}

async fn exchange_account_handler(
    State(app): State<Arc<App>>,
    AxumPath(account_id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let expected =
        std::env::var("GRID_EXCHANGE_READ_TOKEN").map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let authorized = !expected.is_empty()
        && headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            == Some(format!("Bearer {expected}").as_str());
    if !authorized {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if uuid::Uuid::parse_str(&account_id).is_err() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let replica =
        ChainReplica::load(&app.config_dir).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let state = match &replica {
        Some(chain) => chain
            .exchange_state()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
        None => ExchangeStateV1::default(),
    };
    let balances = state.balances.get(&account_id).cloned().unwrap_or_default();
    let orders = state
        .orders
        .values()
        .filter(|order| order.owner == account_id)
        .cloned()
        .collect::<Vec<_>>();
    Ok(Json(serde_json::json!({
        "version": state.version,
        "accountId": account_id,
        "sequence": state.sequence,
        "stateRoot": state.state_root().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
        "chainHeight": replica.as_ref().map(|chain| chain.tip().height),
        "balances": balances,
        "orders": orders,
        "chipsPerGrid": crate::chain::CHIPS_PER_GRID.to_string(),
    })))
}

async fn exchange_transition_handler(
    State(app): State<Arc<App>>,
    Json(envelope): Json<SignedExchangeIntent>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let configured = std::env::var("GRID_EXCHANGE_SEQUENCER_PUBKEY").map_err(|_| {
        api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "exchange sequencer is not configured",
        )
    })?;
    if envelope.public_key != configured {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "exchange transition signer is not authorized",
        ));
    }
    let _guard = app.transition_lock.lock().await;
    let native_state = ChainState::load(&app.config_dir).map_err(internal_error)?;
    let mut replica = ChainReplica::load(&app.config_dir)
        .map_err(internal_error)?
        .ok_or_else(|| api_error(StatusCode::SERVICE_UNAVAILABLE, "chain is not initialized"))?;
    // Signed GRID blocks are the source of truth. Rebuild the current exchange
    // state from the replica instead of trusting a separately persisted file.
    let mut next_exchange = replica.exchange_state().map_err(internal_error)?;
    next_exchange
        .apply_signed(&envelope, &replica.chain_id)
        .map_err(bad_request)?;
    let block = replica
        .append_exchange_block(
            &app.keys,
            &native_state,
            &next_exchange,
            vec![envelope.clone()],
        )
        .map_err(internal_error)?;
    replica.save(&app.config_dir).map_err(internal_error)?;
    // Best-effort local cache for operator inspection. A cache write can never
    // decide whether an already-persisted signed block was committed.
    if let Err(error) = next_exchange.save(&app.config_dir) {
        eprintln!("exchange state cache write failed: {error}");
    }
    Ok(Json(serde_json::json!({
        "ok": true,
        "transitionId": envelope.intent.transition_id,
        "sequence": next_exchange.sequence,
        "exchangeStateRoot": next_exchange.state_root().map_err(internal_error)?,
        "height": block.height,
        "blockHash": block_hash(&block).unwrap_or_default(),
    })))
}

async fn wallet_handler(
    State(app): State<Arc<App>>,
    AxumPath(address): AxumPath<String>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let address =
        crate::address::normalize_address(&address).map_err(|_| StatusCode::BAD_REQUEST)?;
    let state = ChainState::load(&app.config_dir).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let replica =
        ChainReplica::load(&app.config_dir).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let (chain_id, height, tip_hash) = match replica {
        Some(chain) => (
            Some(chain.chain_id.clone()),
            Some(chain.tip().height),
            Some(block_hash(chain.tip()).unwrap_or_default()),
        ),
        None => (None, None, None),
    };
    let activity = state
        .txs
        .iter()
        .rev()
        .filter(|tx| {
            tx.from.as_deref() == Some(address.as_str())
                || tx.to.as_deref() == Some(address.as_str())
        })
        .take(100)
        .cloned()
        .collect::<Vec<_>>();

    Ok(Json(serde_json::json!({
        "version": 1,
        "address": address,
        "balance": state.balance(&address),
        "nextNonce": state.next_account_nonce(&address)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
        "activity": activity,
        "chainId": chain_id,
        "height": height,
        "tipHash": tip_hash,
    })))
}

async fn wallet_nonce_handler(
    State(app): State<Arc<App>>,
    AxumPath(address): AxumPath<String>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let address =
        crate::address::normalize_address(&address).map_err(|_| StatusCode::BAD_REQUEST)?;
    let state = ChainState::load(&app.config_dir).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let next_nonce = state
        .next_account_nonce(&address)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(serde_json::json!({
        "address": address,
        "nextNonce": next_nonce,
    })))
}

async fn transaction_handler(
    State(app): State<Arc<App>>,
    Json(envelope): Json<SignedArcSend>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let _guard = app.transition_lock.lock().await;
    let mut state = ChainState::load(&app.config_dir).map_err(internal_error)?;
    let mut replica = ChainReplica::load(&app.config_dir)
        .map_err(internal_error)?
        .ok_or_else(|| api_error(StatusCode::SERVICE_UNAVAILABLE, "chain is not initialized"))?;
    let expected_nonce = state
        .next_account_nonce(&envelope.intent.from)
        .map_err(bad_request)?;
    let amount =
        validate_signed_send(&envelope, &replica.chain_id, expected_nonce).map_err(bad_request)?;

    let mut next_state = state.clone();
    next_state
        .commit_account_nonce(&envelope.intent.from, envelope.intent.nonce)
        .map_err(bad_request)?;
    let tx = next_state
        .transfer(
            &envelope.intent.from,
            &envelope.intent.to,
            amount,
            if envelope.intent.memo.is_empty() {
                None
            } else {
                Some(envelope.intent.memo.clone())
            },
            Some(envelope.signature.clone()),
        )
        .map_err(bad_request)?;
    let block = replica
        .append_leader_block(&app.keys, &next_state, vec![tx.clone()])
        .map_err(internal_error)?;

    // Both values are fully validated in memory before either durable write.
    next_state.save(&app.config_dir).map_err(internal_error)?;
    replica.save(&app.config_dir).map_err(internal_error)?;
    state = next_state;

    Ok(Json(serde_json::json!({
        "ok": true,
        "transaction": tx,
        "height": block.height,
        "blockHash": block_hash(&block).unwrap_or_default(),
        "nextNonce": state.next_account_nonce(&envelope.intent.from)
            .map_err(internal_error)?,
    })))
}

fn api_error(status: StatusCode, message: impl ToString) -> (StatusCode, Json<serde_json::Value>) {
    (
        status,
        Json(serde_json::json!({
            "ok": false,
            "error": message.to_string(),
        })),
    )
}

fn bad_request(error: impl ToString) -> (StatusCode, Json<serde_json::Value>) {
    api_error(StatusCode::BAD_REQUEST, error)
}

fn internal_error(error: impl ToString) -> (StatusCode, Json<serde_json::Value>) {
    eprintln!("[genesis] transaction error: {}", error.to_string());
    api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal transaction error",
    )
}

async fn health(State(app): State<Arc<App>>) -> Result<Json<serde_json::Value>, StatusCode> {
    let s = open_store(&app)?;
    let replica =
        ChainReplica::load(&app.config_dir).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let chain = replica.as_ref().map(|chain| {
        let tip = chain.tip();
        serde_json::json!({
            "id": chain.chain_id,
            "height": tip.height,
            "tipHash": block_hash(tip).unwrap_or_default(),
            "leaderPubkey": chain.leader_pubkey,
            "maxSupply": chain.max_supply,
            "blocks": chain.blocks.len(),
        })
    });
    Ok(Json(serde_json::json!({
        "ok": true,
        "role": "genesis",
        "phase": 0,
        "epoch": s.epoch(),
        "minimumCliVersion": crate::version_gate::configured_minimum(),
        "tracked": s.list_tracked().len(),
        "banned": s.list_banned().len(),
        "tsl": "bitcoin",
        "authority": ["track_peers", "ban_peers"],
        "chain": chain,
    })))
}

async fn chain_handler(State(app): State<Arc<App>>) -> Result<Json<serde_json::Value>, StatusCode> {
    let chain = ChainReplica::load(&app.config_dir)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    // The Genesis operator is the canonical block producer, so its local
    // ChainState holds the authoritative supply totals (minted/burned/
    // circulating) for the entire signed chain — not any single peer's view.
    let state = ChainState::load(&app.config_dir).unwrap_or_default();
    let balances_sum: f64 = state.accounts.values().sum();
    let unclaimed_sum: f64 = state.unclaimed.iter().map(|l| l.amount).sum();
    let blocks = chain
        .blocks
        .iter()
        .rev()
        .take(25)
        .map(|block| {
            serde_json::json!({
                "height": block.height,
                "hash": block_hash(block).unwrap_or_default(),
                "previousHash": block.previous_hash,
                "timestamp": block.timestamp,
                "stateRoot": block.state_root,
                "transactions": block.transactions.len(),
                "settlements": block.settlements.len(),
            })
        })
        .collect::<Vec<_>>();
    Ok(Json(serde_json::json!({
        "chainId": chain.chain_id,
        "leaderPubkey": chain.leader_pubkey,
        "maxSupply": chain.max_supply,
        "height": chain.tip().height,
        "tipHash": block_hash(chain.tip()).unwrap_or_default(),
        "recoveryKeys": chain.recovery_pubkeys.len(),
        "totalMinted": state.total_minted,
        "circulating": state.circulating(),
        "totalBurned": state.total_burned,
        "mintHeadroom": state.mint_headroom(),
        "accounts": state.accounts.len(),
        "unclaimedLots": state.unclaimed.len(),
        "balancesSum": balances_sum,
        "unclaimedSum": unclaimed_sum,
        "blocks": blocks,
    })))
}

async fn pubkey_handler(
    State(app): State<Arc<App>>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let s = open_store(&app)?;
    Ok(Json(serde_json::json!({
        "genesis_pubkey": s.keys().public_hex(),
    })))
}

async fn truth_handler(State(app): State<Arc<App>>) -> Result<Json<serde_json::Value>, StatusCode> {
    let s = open_store(&app)?;
    let snap = s
        .snapshot()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(serde_json::to_value(snap).unwrap()))
}

#[derive(Deserialize)]
struct AnnounceBody {
    peer_id: String,
    name: Option<String>,
    listen: Option<String>,
    class: Option<String>,
}

/// Log announce only — never mutates ban list; never auto-trusts.
async fn announce_handler(
    State(_app): State<Arc<App>>,
    Json(body): Json<AnnounceBody>,
) -> Json<serde_json::Value> {
    println!(
        "[genesis] announce peer_id={} name={} listen={} class={} (not auto-tracked)",
        body.peer_id,
        body.name.as_deref().unwrap_or("-"),
        body.listen.as_deref().unwrap_or("-"),
        body.class.as_deref().unwrap_or("-"),
    );
    let _hint = TrackedPeer {
        peer_id: body.peer_id.clone(),
        name: body.name.unwrap_or_default(),
        listen: body.listen.unwrap_or_default(),
        class: body.class.unwrap_or_else(|| "S".into()),
        tracked_at: String::new(),
    };
    Json(serde_json::json!({
        "ok": true,
        "accepted": "announce_logged",
        "note": "Genesis must run: grid genesis track — bans never apply from announce",
    }))
}

// ─── coordinator-verified reward import ──────────────────────────────

#[derive(Deserialize)]
struct ImportLot {
    job_id: String,
    node_id: String,
    amount: f64,
    claimed: bool,
}

#[derive(Deserialize)]
struct ImportRewardsRequest {
    address: String,
    public_key: String,
    signature: String,
    lots: Vec<ImportLot>,
}

/// Verify each lot against the coordinator before crediting on the canonical chain.
/// Anti-cheat: Genesis calls `GET /v1/jobs/:id` for every lot and checks
/// status==verified, earnCredits>=amount, assignedNodeId==node_id.
async fn import_rewards_handler(
    State(app): State<Arc<App>>,
    Json(req): Json<ImportRewardsRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let _guard = app.transition_lock.lock().await;

    // 1. Verify wallet signature over the lot list.
    let pk_bytes = hex::decode(&req.public_key).map_err(|e| bad_request(format!("bad pubkey hex: {e}")))?;
    let pk_arr: [u8; 32] = pk_bytes
        .as_slice()
        .try_into()
        .map_err(|_| bad_request("pubkey must be 32 bytes"))?;
    let vk = VerifyingKey::from_bytes(&pk_arr).map_err(|_| bad_request("invalid pubkey"))?;
    let sig_bytes = hex::decode(&req.signature).map_err(|e| bad_request(format!("bad sig hex: {e}")))?;
    let sig_arr: [u8; 64] = sig_bytes
        .as_slice()
        .try_into()
        .map_err(|_| bad_request("signature must be 64 bytes"))?;
    let sig = Signature::from_bytes(&sig_arr);

    let mut msg = format!("GRID-IMPORT-v1\n{}\n{}\n", req.address, req.lots.len());
    for lot in &req.lots {
        msg.push_str(&format!(
            "{}|{}|{:.12}|{}\n",
            lot.job_id, lot.node_id, lot.amount, lot.claimed
        ));
    }
    vk.verify(msg.as_bytes(), &sig)
        .map_err(|_| bad_request("invalid wallet signature"))?;

    // 2. Verify the pubkey matches the claimed address.
    let derived = encode_payment_hex(&req.public_key)
        .map_err(|e| bad_request(format!("address derivation failed: {e}")))?;
    if derived != req.address {
        return Err(bad_request("pubkey does not match address"));
    }

    // 3. Verify each lot with the coordinator.
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| internal_error(format!("http client build failed: {e}")))?;

    let mut verified: Vec<(&ImportLot, String)> = Vec::new();
    let mut rejected: Vec<serde_json::Value> = Vec::new();

    for lot in &req.lots {
        let url = format!("{}/v1/jobs/{}", app.coordinator_url, lot.job_id);
        match client.get(&url).send().await {
            Ok(resp) if resp.status().is_success() => {
                let job: serde_json::Value = resp
                    .json()
                    .await
                    .map_err(|e| internal_error(format!("coordinator parse error: {e}")))?;
                let status = job["status"].as_str().unwrap_or("");
                let earn = job["earnCredits"].as_f64().unwrap_or(0.0);
                let assigned_node = job["assignedNodeId"].as_str().unwrap_or("");
                let result_commitment = job["resultCommitment"].as_str().unwrap_or("");

                if status == "verified"
                    && earn >= lot.amount
                    && assigned_node == lot.node_id
                {
                    verified.push((lot, result_commitment.to_string()));
                } else {
                    rejected.push(serde_json::json!({
                        "jobId": lot.job_id,
                        "reason": "coordinator verification failed",
                        "status": status,
                        "earnCredits": earn,
                        "assignedNodeId": assigned_node,
                    }));
                }
            }
            Ok(resp) => {
                rejected.push(serde_json::json!({
                    "jobId": lot.job_id,
                    "reason": format!("coordinator returned HTTP {}", resp.status()),
                }));
            }
            Err(e) => {
                rejected.push(serde_json::json!({
                    "jobId": lot.job_id,
                    "reason": format!("coordinator unreachable: {e}"),
                }));
            }
        }
    }

    // 4. Credit verified lots on the canonical chain.
    let state = ChainState::load(&app.config_dir).map_err(internal_error)?;
    let replica = ChainReplica::load(&app.config_dir)
        .map_err(internal_error)?
        .ok_or_else(|| api_error(StatusCode::SERVICE_UNAVAILABLE, "chain is not initialized"))?;

    let mut next_state = state.clone();
    let mut imported = 0u64;
    let mut credited = 0.0f64;

    for (lot, commitment) in &verified {
        let actual = if lot.claimed {
            next_state.import_claimed_lot(
                &req.address,
                &lot.node_id,
                &lot.job_id,
                lot.amount,
                commitment,
            )
        } else {
            next_state.mint_unclaimed(
                &lot.node_id,
                &lot.job_id,
                lot.amount,
                commitment,
            )
        };
        if actual > 0.0 {
            imported += 1;
            credited += actual;
        }
    }

    if imported == 0 {
        return Ok(Json(serde_json::json!({
            "ok": true,
            "imported": 0,
            "verified": verified.len(),
            "rejected": rejected.len(),
            "rejectedLots": rejected,
            "note": "no new lots to import (all already settled or rejected)",
        })));
    }

    // 5. Append a signed block with the import transactions.
    let mut next_replica = replica.clone();
    let block = next_replica
        .append_leader_block(&app.keys, &next_state, vec![])
        .map_err(internal_error)?;

    next_state.save(&app.config_dir).map_err(internal_error)?;
    next_replica.save(&app.config_dir).map_err(internal_error)?;

    let balance = next_state.balance(&req.address);

    println!(
        "[genesis] import-rewards: {} lots imported ({:.6} GRID), {} rejected, balance={:.6}",
        imported, credited, rejected.len(), balance
    );

    Ok(Json(serde_json::json!({
        "ok": true,
        "imported": imported,
        "credited": credited,
        "verified": verified.len(),
        "rejected": rejected.len(),
        "rejectedLots": rejected,
        "height": block.height,
        "blockHash": block_hash(&block).unwrap_or_default(),
        "balance": balance,
    })))
}
