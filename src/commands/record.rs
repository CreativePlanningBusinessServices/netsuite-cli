use serde_json::{Value, json};

use crate::client::{NsClient, NsResponse};
use crate::error::CliError;

const DEFAULT_PAGE_LIMIT: u64 = 1000;
const CREATE_FORM_ACCEPT: &str = "application/vnd.oracle.resource+json; type=create-form";
const EDIT_FORM_ACCEPT: &str = "application/vnd.oracle.resource+json; type=edit-form";
const SELECT_OPTIONS_ACCEPT: &str = "application/vnd.oracle.resource+json; type=select-options";

/// Fetches record `record_id` of `record_type`, optionally narrowed to `sub_path` (a sublist or
/// sub-resource under the record).
///
/// # Errors
///
/// Returns any error from the request (see [`NsClient::request`]).
pub async fn get(
    client: &NsClient,
    record_type: &str,
    record_id: &str,
    fields: Option<String>,
    expand_sub_resources: bool,
    sub_path: Option<String>,
) -> Result<Value, CliError> {
    let query = view_query(fields, expand_sub_resources);
    let mut path = format!("/services/rest/record/v1/{record_type}/{record_id}");
    if let Some(sub) = sub_path {
        let sub = sub.trim_matches('/');
        if !sub.is_empty() {
            path.push('/');
            path.push_str(sub);
        }
    }
    let response = client
        .request(reqwest::Method::GET, &path, &query, &[], None)
        .await?;
    Ok(response.body.unwrap_or(Value::Null))
}

/// NetSuite's documented maximum page count for a single listing traversal.
const MAX_PAGES: u32 = 1000;

/// Lists records of `record_type`. With `fetch_all` it follows pagination, up to NetSuite's page
/// cap, and merges the pages; otherwise it returns the single page at `offset`.
///
/// # Errors
///
/// Returns any error from a page request (see [`NsClient::request`]). With `fetch_all`, an error
/// on any page fails the whole call.
pub async fn list(
    client: &NsClient,
    record_type: &str,
    q_filter: Option<String>,
    limit: Option<u64>,
    offset: Option<u64>,
    fetch_all: bool,
) -> Result<Value, CliError> {
    let page_limit = limit.unwrap_or(DEFAULT_PAGE_LIMIT);
    let mut page_offset = offset.unwrap_or(0);
    let mut merged_items: Vec<Value> = Vec::new();
    let mut pages_fetched: u32 = 0;
    loop {
        let mut query: Vec<(&str, String)> = vec![
            ("limit", page_limit.to_string()),
            ("offset", page_offset.to_string()),
        ];
        if let Some(ref filter) = q_filter {
            query.push(("q", filter.clone()));
        }
        let response = client
            .request(
                reqwest::Method::GET,
                &format!("/services/rest/record/v1/{record_type}"),
                &query,
                &[],
                None,
            )
            .await?;
        let page = response.body.unwrap_or(Value::Null);
        if !fetch_all {
            return Ok(page);
        }
        pages_fetched += 1;
        let page_item_count = page["items"].as_array().map_or(0, Vec::len);
        merged_items.extend(page["items"].as_array().cloned().unwrap_or_default());

        let total = page["totalResults"].clone();
        let has_more = page["hasMore"].as_bool() == Some(true);
        if !has_more {
            return Ok(json!({
                "items": merged_items, "count": merged_items.len(),
                "hasMore": false, "totalResults": total,
                "offset": 0, "links": [],
            }));
        }
        // A page that claims more results but contributes nothing means the
        // server is misbehaving; stop rather than looping forever. Likewise,
        // never traverse past NetSuite's documented page cap.
        if page_item_count == 0 || pages_fetched >= MAX_PAGES {
            return Ok(json!({
                "items": merged_items, "count": merged_items.len(),
                "hasMore": true, "totalResults": total,
                "offset": 0, "links": [],
            }));
        }
        page_offset += page_limit;
    }
}

/// Creates a record of `record_type` from `body` and returns its id and location.
///
/// # Errors
///
/// Returns any error from the request (see [`NsClient::request`]), and [`CliError::Api`] if the
/// request succeeds but the response has no `Location` header, since the new id is then unknown.
pub async fn create(
    client: &NsClient,
    record_type: &str,
    body: Value,
    replace_sublists: Option<String>,
) -> Result<Value, CliError> {
    let mut query: Vec<(&str, String)> = Vec::new();
    if let Some(sublists) = replace_sublists {
        query.push(("replace", sublists));
    }
    let response = client
        .request(
            reqwest::Method::POST,
            &format!("/services/rest/record/v1/{record_type}"),
            &query,
            &[],
            Some(&body),
        )
        .await?;
    created_record_result(response, "create")
}

/// Updates record `record_id` of `record_type` with the fields in `body`.
///
/// # Errors
///
/// Returns any error from the request (see [`NsClient::request`]).
pub async fn update(
    client: &NsClient,
    record_type: &str,
    record_id: &str,
    body: Value,
    replace_sublists: Option<String>,
) -> Result<Value, CliError> {
    let mut query: Vec<(&str, String)> = Vec::new();
    if let Some(sublists) = replace_sublists {
        query.push(("replace", sublists));
    }
    client
        .request(
            reqwest::Method::PATCH,
            &format!("/services/rest/record/v1/{record_type}/{record_id}"),
            &query,
            &[],
            Some(&body),
        )
        .await?;
    Ok(json!({"updated": true, "id": record_id}))
}

/// Creates or replaces the record of `record_type` identified by `external_id`.
///
/// # Errors
///
/// Returns any error from the request (see [`NsClient::request`]).
pub async fn upsert(
    client: &NsClient,
    record_type: &str,
    external_id: &str,
    body: Value,
) -> Result<Value, CliError> {
    client
        .request(
            reqwest::Method::PUT,
            &format!("/services/rest/record/v1/{record_type}/eid:{external_id}"),
            &[],
            &[],
            Some(&body),
        )
        .await?;
    Ok(json!({"upserted": true, "externalId": external_id}))
}

/// Deletes record `record_id` of `record_type`.
///
/// # Errors
///
/// Returns any error from the request (see [`NsClient::request`]).
pub async fn delete(
    client: &NsClient,
    record_type: &str,
    record_id: &str,
) -> Result<Value, CliError> {
    client
        .request(
            reqwest::Method::DELETE,
            &format!("/services/rest/record/v1/{record_type}/{record_id}"),
            &[],
            &[],
            None,
        )
        .await?;
    Ok(json!({"deleted": true, "id": record_id}))
}

/// Previews the create form for `record_type` without creating a record.
///
/// # Errors
///
/// Returns any error from the request (see [`NsClient::request`]).
pub async fn create_form(
    client: &NsClient,
    record_type: &str,
    body: Option<Value>,
    fields: Option<String>,
    expand_sub_resources: bool,
) -> Result<Value, CliError> {
    let query = view_query(fields, expand_sub_resources);
    let request_body = body.unwrap_or_else(|| json!({}));
    let response = client
        .request(
            reqwest::Method::POST,
            &format!("/services/rest/record/v1/{record_type}"),
            &query,
            &[("Accept", CREATE_FORM_ACCEPT)],
            Some(&request_body),
        )
        .await?;
    Ok(response.body.unwrap_or(Value::Null))
}

/// Previews the edit form for record `record_id` without saving changes.
///
/// # Errors
///
/// Returns any error from the request (see [`NsClient::request`]).
pub async fn edit_form(
    client: &NsClient,
    record_type: &str,
    record_id: &str,
    body: Option<Value>,
    fields: Option<String>,
    expand_sub_resources: bool,
) -> Result<Value, CliError> {
    let query = view_query(fields, expand_sub_resources);
    let request_body = body.unwrap_or_else(|| json!({}));
    let response = client
        .request(
            reqwest::Method::PATCH,
            &format!("/services/rest/record/v1/{record_type}/{record_id}"),
            &query,
            &[("Accept", EDIT_FORM_ACCEPT)],
            Some(&request_body),
        )
        .await?;
    Ok(response.body.unwrap_or(Value::Null))
}

/// Builds the fields/expandSubResources query pairs shared by `get` and the
/// form-preview operations.
fn view_query(fields: Option<String>, expand_sub_resources: bool) -> Vec<(&'static str, String)> {
    let mut query = Vec::new();
    if let Some(field_list) = fields {
        query.push(("fields", field_list));
    }
    if expand_sub_resources {
        query.push(("expandSubResources", "true".into()));
    }
    query
}

/// Shapes the `{"id", "location"}` result for operations whose success is a 204
/// with a Location header pointing at the record they created (create, transform).
fn created_record_result(response: NsResponse, operation: &str) -> Result<Value, CliError> {
    let Some(location) = response.location else {
        return Err(CliError::Api {
            status: response.status,
            message: format!(
                "{operation} succeeded but no Location header was returned; record id unknown"
            ),
            details: vec![],
        });
    };
    let new_id = location.rsplit('/').next().unwrap_or_default().to_string();
    Ok(json!({"id": new_id, "location": location}))
}

/// Transforms a source record into a `target_type` record. With `form` it previews the transform
/// instead of creating the record.
///
/// # Errors
///
/// Returns any error from the request (see [`NsClient::request`]). Without `form`, also returns
/// [`CliError::Api`] if the request succeeds but the response has no `Location` header, since the
/// new id is then unknown.
#[allow(clippy::too_many_arguments)]
pub async fn transform(
    client: &NsClient,
    source_type: &str,
    source_id: &str,
    target_type: &str,
    body: Option<Value>,
    form: bool,
    fields: Option<String>,
    expand_sub_resources: bool,
) -> Result<Value, CliError> {
    let path =
        format!("/services/rest/record/v1/{source_type}/{source_id}/!transform/{target_type}");
    let request_body = body.unwrap_or_else(|| json!({}));
    if form {
        let query = view_query(fields, expand_sub_resources);
        let response = client
            .request(
                reqwest::Method::POST,
                &path,
                &query,
                &[("Accept", CREATE_FORM_ACCEPT)],
                Some(&request_body),
            )
            .await?;
        return Ok(response.body.unwrap_or(Value::Null));
    }
    let response = client
        .request(reqwest::Method::POST, &path, &[], &[], Some(&request_body))
        .await?;
    created_record_result(response, "transform")
}

/// Attaches the record `attach_type`/`attach_id` to record `record_id` of `record_type`,
/// optionally with a `role`.
///
/// # Errors
///
/// Returns any error from the request (see [`NsClient::request`]).
pub async fn attach(
    client: &NsClient,
    record_type: &str,
    record_id: &str,
    attach_type: &str,
    attach_id: &str,
    role: Option<String>,
) -> Result<Value, CliError> {
    let body = match &role {
        Some(role_id) => json!({"role": {"id": role_id}}),
        None => json!({}),
    };
    client
        .request(
            reqwest::Method::POST,
            &format!(
                "/services/rest/record/v1/{record_type}/{record_id}/!attach/{attach_type}/{attach_id}"
            ),
            &[],
            &[],
            Some(&body),
        )
        .await?;
    Ok(json!({
        "attached": true, "type": record_type, "id": record_id,
        "attachedType": attach_type, "attachedId": attach_id,
    }))
}

/// Detaches the record `detach_type`/`detach_id` from record `record_id` of `record_type`.
///
/// # Errors
///
/// Returns any error from the request (see [`NsClient::request`]).
pub async fn detach(
    client: &NsClient,
    record_type: &str,
    record_id: &str,
    detach_type: &str,
    detach_id: &str,
) -> Result<Value, CliError> {
    client
        .request(
            reqwest::Method::POST,
            &format!(
                "/services/rest/record/v1/{record_type}/{record_id}/!detach/{detach_type}/{detach_id}"
            ),
            &[],
            &[],
            Some(&json!({})),
        )
        .await?;
    Ok(json!({
        "detached": true, "type": record_type, "id": record_id,
        "detachedType": detach_type, "detachedId": detach_id,
    }))
}

/// Fetches the select options for `fields`, against an existing record when `record_id` is given
/// or a new record of `record_type` otherwise.
///
/// # Errors
///
/// Returns any error from the request (see [`NsClient::request`]).
#[allow(clippy::too_many_arguments)]
pub async fn select_options(
    client: &NsClient,
    record_type: &str,
    record_id: Option<&str>,
    fields: &str,
    q_filter: Option<String>,
    limit: Option<u64>,
    offset: Option<u64>,
    body: Option<Value>,
) -> Result<Value, CliError> {
    let mut query: Vec<(&str, String)> = vec![("fields", fields.to_string())];
    if let Some(filter) = q_filter {
        query.push(("q", filter));
    }
    if let Some(limit_value) = limit {
        query.push(("limit", limit_value.to_string()));
    }
    if let Some(offset_value) = offset {
        query.push(("offset", offset_value.to_string()));
    }
    let (http_method, path) = match record_id {
        Some(id) => (
            reqwest::Method::PATCH,
            format!("/services/rest/record/v1/{record_type}/{id}"),
        ),
        None => (
            reqwest::Method::POST,
            format!("/services/rest/record/v1/{record_type}"),
        ),
    };
    let request_body = body.unwrap_or_else(|| json!({}));
    let response = client
        .request(
            http_method,
            &path,
            &query,
            &[("Accept", SELECT_OPTIONS_ACCEPT)],
            Some(&request_body),
        )
        .await?;
    Ok(response.body.unwrap_or(Value::Null))
}
