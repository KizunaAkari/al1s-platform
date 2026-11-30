use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;
use uuid::Uuid;

use crate::http::{AdminSessions, inventory_routes};
use crate::inventory::{ComponentInventory, TerminalProfile, assemble};

#[test]
fn inventory_row_projection_matches_python_for_native_and_terminal_observations() {
    let profile_id = "00000000-0000-4000-8000-000000000001";
    let unobserved_id = "00000000-0000-4000-8000-000000000002";
    let cursor: Uuid = unobserved_id.parse().unwrap();
    let observed = json!([
        {"component":"platform","version":"1.0.0","architecture":"amd64","status":"healthy"},
        {"component":"postgresql","version":"invalid value","architecture":"amd64","status":"unavailable"},
        {"component":"qq-bot","version":"1.0.0","architecture":"amd64","status":"healthy"}
    ]);
    let profiles = vec![
        TerminalProfile {
            terminal_id: profile_id.parse().unwrap(),
            display_name: "Online fixture".into(),
            service_status: "online".into(),
            agent_version: "2.0".into(),
            architecture: Some("aarch64".into()),
            observed_at: Some("2026-11-30T12:30:00Z".parse().unwrap()),
            details: json!({"maa":{"version":"5.0","available":true,"execution_ready":false}}),
            last_seen_at: None,
        },
        TerminalProfile {
            terminal_id: cursor,
            display_name: "Offline fixture".into(),
            service_status: "offline".into(),
            agent_version: "2.0".into(),
            architecture: None,
            observed_at: None,
            details: json!({}),
            last_seen_at: None,
        },
    ];
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let backend = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut process = Command::new(python).args([
        "-I", "-B", "-X", "utf8", "-c",
        "import json,sys; from datetime import datetime; from uuid import UUID\n\
         sys.path.insert(0,sys.argv[1])\n\
         from al1s.components.inventory import ComponentInventoryService\n\
         from al1s.components.types import NativeComponent,TerminalProfile\n\
         d=json.load(sys.stdin)\n\
         class Host:\n\
         \tdef inventory(self, *, include_bots):\n\
         \t\tassert not include_bots\n\
         \t\treturn [NativeComponent(**item,observed_at=None) for item in d['observed']]\n\
         class Profiles:\n\
         \tdef list_linux_profiles(self,limit,cursor):\n\
         \t\treturn [TerminalProfile(UUID(row[0]),*row[1:5],datetime.fromisoformat(row[5]) if row[5] else None,row[6]) for row in d['profiles']],UUID(d['cursor'])\n\
         print(ComponentInventoryService(Profiles(), Host()).list().model_dump_json())",
    ]).arg(backend).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let input = json!({
        "observed": observed,
        "profiles": profiles.iter().map(|r| json!([r.terminal_id,r.display_name,r.service_status,r.agent_version,
            r.architecture,r.observed_at,r.details])).collect::<Vec<_>>(),
        "cursor": cursor,
    });
    process
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let output = process.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected: Value = serde_json::from_slice(&output.stdout).unwrap();
    let page = assemble(
        serde_json::from_value(observed).unwrap(),
        profiles,
        Some(cursor),
    );
    assert_eq!(serde_json::to_value(page).unwrap(), expected);
}

#[tokio::test]
async fn unauthenticated_inventory_does_not_checkout_a_database_connection() {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://fixture:fixture@127.0.0.1:1/component_test")
        .unwrap();
    let router = inventory_routes(
        Arc::new(AdminSessions::new("fixture-password", true, vec![])),
        ComponentInventory::new(pool.clone(), None),
    );
    let response = router
        .oneshot(
            Request::builder()
                .uri("/api/v1/components/inventory")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(pool.size(), 0);
}
