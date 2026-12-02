//! Live smoke tests against a real NetSuite sandbox account.
//!
//! Unlike the rest of the test suite (wiremock only, no real keychain), these hit the actual
//! NetSuite REST API and the real OS keychain through `context_for`, using an account alias
//! that must already exist in the local config (see README's "NetSuite setup" sections for how
//! to create one with `netsuite-cli account add`). They are all `#[ignore]`d so `cargo test`
//! never runs them by accident; run them explicitly with:
//!
//!   NETSUITE_LIVE_ALIAS=<alias> cargo test --test live_smoke -- --ignored
//!
//! CI only compiles this file (`cargo test` builds ignored tests without running them); it
//! never has sandbox credentials to run them with.

use std::time::Duration;

use netsuite_cli::commands::describe::{self, MetadataFormat};
use netsuite_cli::commands::record;
use netsuite_cli::commands::suiteql;
use netsuite_cli::commands::system;
use netsuite_cli::context::context_for;

fn live_alias() -> String {
    std::env::var("NETSUITE_LIVE_ALIAS").expect(
        "NETSUITE_LIVE_ALIAS must be set to an existing account alias to run live smoke tests",
    )
}

/// Equivalent of `netsuite-cli account test`: resolves the alias through the real config +
/// keychain, mints a real OAuth token, and fetches the metadata catalog.
#[tokio::test]
#[ignore = "hits a real NetSuite sandbox; run with NETSUITE_LIVE_ALIAS=<alias> cargo test --test live_smoke -- --ignored"]
async fn metadata_catalog_is_reachable_with_stored_credentials() {
    let alias = live_alias();
    let context = context_for(Some(&alias)).expect("account context resolves from local config");

    let response = context
        .client
        .request(
            reqwest::Method::GET,
            "/services/rest/record/v1/metadata-catalog",
            &[("select", "currency".to_string())],
            &[("Accept", "application/json")],
            None,
        )
        .await
        .expect("metadata catalog request succeeds");

    let body = response
        .body
        .expect("metadata catalog response has a JSON body");

    // With ?select=, NetSuite returns the record type object directly; without it,
    // the response is an {"items": [...]} collection.
    let describes_currency = body["name"] == "currency"
        || body["items"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["name"] == "currency"));
    assert!(
        describes_currency,
        "expected the currency record type in the catalog: {body}"
    );
}

/// Equivalent of `netsuite-cli suiteql "SELECT id FROM currency"`; exercises the
/// `Prefer: transient` SuiteQL path end to end.
#[tokio::test]
#[ignore = "hits a real NetSuite sandbox; run with NETSUITE_LIVE_ALIAS=<alias> cargo test --test live_smoke -- --ignored"]
async fn suiteql_select_id_from_currency_returns_rows() {
    let alias = live_alias();
    let context = context_for(Some(&alias)).expect("account context resolves from local config");

    let result = suiteql::run(
        &context.client,
        "SELECT id FROM currency",
        None,
        None,
        false,
    )
    .await
    .expect("suiteql query succeeds");

    let items = result["items"]
        .as_array()
        .expect("suiteql response has an items array");
    assert!(!items.is_empty(), "expected at least one currency row");
}

/// Equivalent of `netsuite-cli describe currency`; uses a tempdir for the metadata cache so
/// this test never touches the real `~/.cache/netsuite-cli` (or platform equivalent) directory.
#[tokio::test]
#[ignore = "hits a real NetSuite sandbox; run with NETSUITE_LIVE_ALIAS=<alias> cargo test --test live_smoke -- --ignored"]
async fn describe_currency_returns_schema_metadata() {
    let alias = live_alias();
    let context = context_for(Some(&alias)).expect("account context resolves from local config");
    let cache_dir = tempfile::tempdir().expect("tempdir for metadata cache");

    let metadata = describe::describe_type(
        &context.client,
        "currency",
        MetadataFormat::Schema,
        cache_dir.path(),
        false,
        Duration::from_secs(3600),
    )
    .await
    .expect("describe currency succeeds");

    assert_eq!(
        metadata["type"], "object",
        "expected a JSON Schema object for currency: {metadata}"
    );
}

/// Equivalent of `netsuite-cli system server-time`.
#[tokio::test]
#[ignore = "hits a real NetSuite sandbox; run with NETSUITE_LIVE_ALIAS=<alias> cargo test --test live_smoke -- --ignored"]
async fn server_time_returns_utc_timestamp() {
    let alias = live_alias();
    let context = context_for(Some(&alias)).expect("account context resolves from local config");

    let server_time = system::server_time(&context.client)
        .await
        .expect("serverTime request succeeds");

    let timestamp = server_time["serverTime"]
        .as_str()
        .expect("serverTime is a string");
    assert!(
        timestamp.ends_with('Z'),
        "expected UTC timestamp: {timestamp}"
    );
}

/// Equivalent of `netsuite-cli system governance-limits`.
#[tokio::test]
#[ignore = "hits a real NetSuite sandbox; run with NETSUITE_LIVE_ALIAS=<alias> cargo test --test live_smoke -- --ignored"]
async fn governance_limits_reports_concurrency() {
    let alias = live_alias();
    let context = context_for(Some(&alias)).expect("account context resolves from local config");

    let limits = system::governance_limits(&context.client)
        .await
        .expect("governanceLimits request succeeds");

    assert!(limits.is_object(), "expected a limits object: {limits}");
}

/// Equivalent of `netsuite-cli record select-options customer --fields entitystatus --limit 5`.
#[tokio::test]
#[ignore = "hits a real NetSuite sandbox; run with NETSUITE_LIVE_ALIAS=<alias> cargo test --test live_smoke -- --ignored"]
async fn select_options_lists_customer_entity_statuses() {
    let alias = live_alias();
    let context = context_for(Some(&alias)).expect("account context resolves from local config");

    let options = record::select_options(
        &context.client,
        "customer",
        None,
        "entitystatus",
        None,
        Some(5),
        None,
        None,
    )
    .await
    .expect("select-options request succeeds");

    assert!(
        options["entitystatus"]["_selectOptions"]["items"].is_array(),
        "expected _selectOptions items for entitystatus: {options}"
    );
}

/// Equivalent of `netsuite-cli saved-search <id> --type <record_type>`; exercises SOAP
/// saved-search execution end to end with stored TBA secrets.
#[tokio::test]
#[ignore = "hits a real NetSuite sandbox; needs account soap-auth + NETSUITE_LIVE_SAVED_SEARCH(_TYPE)"]
async fn saved_search_runs_over_soap_with_stored_tba_token() {
    let alias = live_alias();
    let saved_search_id = std::env::var("NETSUITE_LIVE_SAVED_SEARCH")
        .expect("NETSUITE_LIVE_SAVED_SEARCH must name a saved search id");
    let record_type = std::env::var("NETSUITE_LIVE_SAVED_SEARCH_TYPE")
        .expect("NETSUITE_LIVE_SAVED_SEARCH_TYPE must name the record type");

    let config = netsuite_cli::config::Config::load(
        &netsuite_cli::config::default_config_path().expect("home directory resolves"),
    )
    .expect("config loads");
    let account_id = config.accounts[&alias].account_id.clone();
    let store = netsuite_cli::secrets::KeyringStore;
    let secrets = netsuite_cli::secrets::SecretStore::get_tba(&store, &alias)
        .expect("keychain readable")
        .expect("run `netsuite-cli account soap-auth` first");
    let soap = netsuite_cli::soap::SoapClient::new(
        reqwest::Client::new(),
        &netsuite_cli::account::rest_base(&account_id),
        &account_id,
        secrets,
    )
    .expect("token present");

    let result = netsuite_cli::commands::saved_search::run(
        &soap,
        &saved_search_id,
        &record_type,
        Some(5),
        false,
    )
    .await
    .expect("saved search executes");
    assert!(result["totalRecords"].as_u64().is_some());
    assert!(result["items"].is_array());
}

/// Equivalent of `netsuite-cli saved-search <id> --type customrecord`; verifies SOAP
/// saved-search execution works with custom record types.
#[tokio::test]
#[ignore = "hits a real NetSuite sandbox; needs NETSUITE_LIVE_CUSTOM_SAVED_SEARCH"]
async fn custom_record_saved_search_works_with_saved_search_id_alone() {
    let alias = live_alias();
    let saved_search_id = std::env::var("NETSUITE_LIVE_CUSTOM_SAVED_SEARCH")
        .expect("NETSUITE_LIVE_CUSTOM_SAVED_SEARCH must name a saved search id");
    let record_type = "customrecord";

    let config = netsuite_cli::config::Config::load(
        &netsuite_cli::config::default_config_path().expect("home directory resolves"),
    )
    .expect("config loads");
    let account_id = config.accounts[&alias].account_id.clone();
    let store = netsuite_cli::secrets::KeyringStore;
    let secrets = netsuite_cli::secrets::SecretStore::get_tba(&store, &alias)
        .expect("keychain readable")
        .expect("run `netsuite-cli account soap-auth` first");
    let soap = netsuite_cli::soap::SoapClient::new(
        reqwest::Client::new(),
        &netsuite_cli::account::rest_base(&account_id),
        &account_id,
        secrets,
    )
    .expect("token present");

    let result = netsuite_cli::commands::saved_search::run(
        &soap,
        &saved_search_id,
        record_type,
        Some(5),
        false,
    )
    .await
    .expect("saved search executes");
    assert!(result["totalRecords"].as_u64().is_some());
    assert!(result["items"].is_array());
}
