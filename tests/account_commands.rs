mod common;

use common::client_for;
use netsuite_cli::commands::account;
use netsuite_cli::error::CliError;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[test]
fn list_on_empty_config_returns_empty_array() {
    let temp_dir = tempfile::tempdir().unwrap();
    let config_path = temp_dir.path().join("nope.toml");
    let listing = account::list(&config_path).unwrap();
    assert_eq!(listing, serde_json::json!({"accounts": []}));
}

#[tokio::test]
async fn test_calls_server_time_and_returns_ok() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/services/rest/system/v1/serverTime"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "serverTime": "2026-01-01T00:00:00.000Z"
        })))
        .mount(&server)
        .await;

    let result = account::test(&client_for(&server), "prod").await.unwrap();
    assert_eq!(result, serde_json::json!({"alias": "prod", "ok": true}));
}

#[tokio::test]
async fn test_propagates_api_error_on_failure() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/services/rest/system/v1/serverTime"))
        .respond_with(ResponseTemplate::new(400))
        .mount(&server)
        .await;

    let test_result = account::test(&client_for(&server), "prod").await;
    assert!(matches!(test_result, Err(CliError::Api { .. })));
}
