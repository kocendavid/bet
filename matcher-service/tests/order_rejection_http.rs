use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use matcher_service::admin::{AdminAuthorizer, AdminController};
use matcher_service::http::{router, AppState};
use matcher_service::ledger::{FillIntent, LedgerAdapter, LedgerError, ReservationKindLocal};
use matcher_service::order_index::OrderIndex;
use matcher_service::risk::RiskLimits;
use matcher_service::sharding::ShardRuntime;
use matcher_service::streaming::{StaticTokenAuthorizer, StreamHub, WsAuthorizer};
use serde_json::{json, Value};
use tempfile::tempdir;
use tower::ServiceExt;

#[derive(Default, Clone)]
struct NoopLedger;

#[tonic::async_trait]
impl LedgerAdapter for NoopLedger {
    async fn reserve_for_order(
        &self,
        _command_id: &str,
        _market_id: &str,
        _outcome_id: &str,
        _user_id: &str,
        _order_id: &str,
        _kind: ReservationKindLocal,
        _amount_czk: i64,
    ) -> Result<(), LedgerError> {
        Ok(())
    }

    async fn release_reservation(
        &self,
        _command_id: &str,
        _order_id: &str,
    ) -> Result<(), LedgerError> {
        Ok(())
    }

    async fn adjust_reservation(
        &self,
        _command_id: &str,
        _order_id: &str,
        _delta_czk: i64,
    ) -> Result<(), LedgerError> {
        Ok(())
    }

    async fn apply_fill(&self, _intent: FillIntent) -> Result<(), LedgerError> {
        Ok(())
    }

    async fn settle_market(
        &self,
        _command_id: &str,
        _idempotency_key: &str,
        _market_id: &str,
        _winning_outcome_id: &str,
        _chunk_size: u32,
    ) -> Result<(), LedgerError> {
        Ok(())
    }
}

async fn test_app() -> axum::Router {
    std::env::set_var("ADMIN_API_TOKENS", "admin-token:admin");
    let data_path = tempdir().unwrap().keep();
    let ledger = NoopLedger;
    let runtime =
        ShardRuntime::new(2, &data_path, ledger.clone(), 0, RiskLimits::default()).unwrap();
    let admin = AdminController::new(&data_path, ledger).await.unwrap();
    router(AppState {
        runtime: Arc::new(runtime),
        order_index: Arc::new(
            OrderIndex::load(
                std::path::Path::new(&data_path).join("admin/order-index.json"),
                48 * 3600,
            )
            .await
            .unwrap(),
        ),
        admin: Arc::new(admin),
        admin_authorizer: AdminAuthorizer::from_env(),
        stream_hub: Arc::new(StreamHub::new()),
        authorizer: Arc::new(StaticTokenAuthorizer::from_env()) as Arc<dyn WsAuthorizer>,
        ws_queue_capacity: 8,
    })
}

async fn post_json(app: &axum::Router, path: &str, body: Value) -> (StatusCode, Value) {
    send(app, "POST", path, body).await
}

async fn delete_json(app: &axum::Router, path: &str, body: Value) -> (StatusCode, Value) {
    send(app, "DELETE", path, body).await
}

async fn send(app: &axum::Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let parsed = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
        json!({
            "raw": String::from_utf8_lossy(&bytes).to_string()
        })
    });
    (status, parsed)
}

fn place_payload(order_id: &str, client_order_id: &str, qty: i64, price: i64) -> Value {
    json!({
        "command_id": format!("cmd-{order_id}"),
        "market_id": "m-test",
        "outcome_id": "yes",
        "user_id": "u1",
        "client_order_id": client_order_id,
        "order_id": order_id,
        "side": "buy",
        "order_type": "limit",
        "limit_price": price,
        "qty": qty,
    })
}

const CLIENT_ID: &str = "00000000-0000-4000-8000-000000000001";
const CLIENT_ID_2: &str = "00000000-0000-4000-8000-000000000002";

#[tokio::test]
async fn place_order_rejects_invalid_client_order_id_with_400() {
    let app = test_app().await;
    let mut payload = place_payload("ord-1", "not-a-uuid", 1, 5000);
    payload["client_order_id"] = json!("not-a-uuid");
    let (status, body) = post_json(&app, "/orders", payload).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["raw"]
        .as_str()
        .unwrap_or("")
        .contains("client_order_id must be a UUID"));
}

#[tokio::test]
async fn place_order_rejects_empty_required_fields_with_400() {
    let app = test_app().await;
    let mut payload = place_payload("ord-2", CLIENT_ID, 1, 5000);
    payload["market_id"] = json!("");
    let (status, _) = post_json(&app, "/orders", payload).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let mut payload = place_payload("ord-3", CLIENT_ID, 1, 5000);
    payload["user_id"] = json!("");
    let (status, _) = post_json(&app, "/orders", payload).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let mut payload = place_payload("", CLIENT_ID, 1, 5000);
    payload["order_id"] = json!("");
    let (status, _) = post_json(&app, "/orders", payload).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn place_order_rejects_nonpositive_qty_and_negative_price_with_400() {
    let app = test_app().await;
    let (status, body) = post_json(&app, "/orders", place_payload("ord-4", CLIENT_ID, 0, 5000)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["raw"].as_str().unwrap_or("").contains("qty"));

    let (status, body) = post_json(
        &app,
        "/orders",
        place_payload("ord-5", CLIENT_ID_2, 1, -1),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["raw"].as_str().unwrap_or("").contains("limit_price"));
}

#[tokio::test]
async fn cancel_order_rejects_empty_user_id_with_400() {
    let app = test_app().await;
    let (status, _) = delete_json(
        &app,
        "/orders/ord-1",
        json!({"command_id":"c1","user_id":""}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn cancel_order_for_unknown_order_returns_structured_response() {
    let app = test_app().await;
    let (status, body) = delete_json(
        &app,
        "/orders/missing",
        json!({"command_id":"c1","user_id":"u1"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "UNKNOWN_ORDER");
    assert_eq!(body["terminal_state"], Value::Null);
    assert_eq!(body["rejection_reason"], Value::Null);
    assert!(body["events"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn cancel_order_persists_terminal_state_when_matcher_reports_not_found() {
    let app = test_app().await;
    // Place an order so the index entry exists
    let (status, _) = post_json(&app, "/orders", place_payload("ord-x", CLIENT_ID, 5, 5000)).await;
    assert_eq!(status, StatusCode::OK);

    // First cancel succeeds (order is resting)
    let (status, first) = delete_json(
        &app,
        "/orders/ord-x",
        json!({"command_id":"cx-1","user_id":"u1"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["status"], "CANCEL_REQUESTED");
    assert_eq!(first["terminal_state"], "CANCELED");
    assert!(first["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["type"] == "order_canceled"));

    // Second cancel: index now says terminal, so we short-circuit with ALREADY_TERMINAL
    let (status, second) = delete_json(
        &app,
        "/orders/ord-x",
        json!({"command_id":"cx-2","user_id":"u1"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second["status"], "ALREADY_TERMINAL");
    assert_eq!(second["terminal_state"], "CANCELED");
}

#[tokio::test]
async fn place_order_is_idempotent_on_duplicate_client_order_id() {
    let app = test_app().await;
    let (status1, first) = post_json(&app, "/orders", place_payload("ord-a", CLIENT_ID, 3, 5000)).await;
    assert_eq!(status1, StatusCode::OK);
    assert_eq!(first["idempotent_replay"], false);

    // Same client_order_id replayed
    let (status2, second) = post_json(&app, "/orders", place_payload("ord-a", CLIENT_ID, 3, 5000)).await;
    assert_eq!(status2, StatusCode::OK);
    assert_eq!(second["idempotent_replay"], true);
    assert!(second["events"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn place_order_rejection_returns_rejected_status_in_body() {
    // Use tight risk limits so the order gets rejected by the runtime
    let data_path = tempdir().unwrap().keep();
    let limits = RiskLimits {
        max_open_orders: 100,
        max_qty_per_order: 1,
        max_notional_per_order_czk: 10_000_000_000,
        max_short_exposure_czk: 10_000_000_000,
        min_tick: 0,
        max_tick: 10_000,
    };
    let runtime = ShardRuntime::new(2, &data_path, NoopLedger, 0, limits).unwrap();
    let admin = AdminController::new(&data_path, NoopLedger).await.unwrap();
    let app = router(AppState {
        runtime: Arc::new(runtime),
        order_index: Arc::new(
            OrderIndex::load(
                std::path::Path::new(&data_path).join("admin/order-index.json"),
                48 * 3600,
            )
            .await
            .unwrap(),
        ),
        admin: Arc::new(admin),
        admin_authorizer: AdminAuthorizer::from_env(),
        stream_hub: Arc::new(StreamHub::new()),
        authorizer: Arc::new(StaticTokenAuthorizer::from_env()) as Arc<dyn WsAuthorizer>,
        ws_queue_capacity: 8,
    });

    // qty=5 exceeds max_qty_per_order=1, runtime emits OrderRejected event.
    let (status, body) = post_json(&app, "/orders", place_payload("ord-r", CLIENT_ID, 5, 5000)).await;
    // Consistent with event-driven design: the HTTP call succeeded but the
    // order itself was rejected. Status is communicated via the body.
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "REJECTED");
    assert!(body["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["type"] == "order_rejected"));
}
