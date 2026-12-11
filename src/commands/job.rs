use serde_json::{Value, json};

use crate::client::NsClient;
use crate::error::CliError;

/// Submits an asynchronous REST request and returns the new job's id and `Location`.
///
/// # Errors
///
/// Returns any error from the submit request (see [`NsClient::request`]), and [`CliError::Api`]
/// if the request succeeds but the response has no `Location` header, since the job id is then
/// unknown.
pub async fn submit(
    client: &NsClient,
    http_method: reqwest::Method,
    path: &str,
    query: &[(String, String)],
    extra_headers: &[(String, String)],
    body: Option<Value>,
    idempotency_key: Option<String>,
) -> Result<Value, CliError> {
    // `Prefer: respond-async` is always forced (async is the point of a job); caller
    // headers like the batch collection content-type are appended after it.
    let owned_headers = submit_headers(idempotency_key.as_deref(), extra_headers);
    let headers: Vec<(&str, &str)> = owned_headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let query_pairs: Vec<(&str, String)> = query
        .iter()
        .map(|(key, value)| (key.as_str(), value.clone()))
        .collect();
    let response = client
        .request(http_method, path, &query_pairs, &headers, body.as_ref())
        .await?;
    let Some(location) = response.location else {
        return Err(CliError::Api {
            status: response.status,
            message: "job submit succeeded but no Location header was returned; job id unknown"
                .into(),
            details: vec![],
        });
    };
    let job_id = location.rsplit('/').next().unwrap_or_default().to_string();
    Ok(json!({"jobId": job_id, "location": location, "status": response.status}))
}

/// Assembles the headers for an async submit: the mandatory `Prefer: respond-async`
/// first, then an optional idempotency key, then any caller-supplied `--header`
/// values (e.g. the `application/vnd.oracle.resource+json; type=collection`
/// content-type required for a batch record-collection write).
#[must_use]
pub fn submit_headers(
    idempotency_key: Option<&str>,
    extra: &[(String, String)],
) -> Vec<(String, String)> {
    let mut headers = vec![("Prefer".to_string(), "respond-async".to_string())];
    if let Some(key) = idempotency_key {
        headers.push(("X-NetSuite-Idempotency-Key".to_string(), key.to_string()));
    }
    headers.extend(extra.iter().cloned());
    headers
}

/// Returns the status of job `job_id`.
///
/// # Errors
///
/// Returns any error from the status request (see [`NsClient::request`]).
pub async fn status(client: &NsClient, job_id: &str) -> Result<Value, CliError> {
    let response = client
        .request(
            reqwest::Method::GET,
            &format!("/services/rest/async/v1/job/{job_id}"),
            &[],
            &[],
            None,
        )
        .await?;
    Ok(response.body.unwrap_or(Value::Null))
}

/// Polls job `job_id` until it completes (1s, backing off to 10s) and returns its final status.
///
/// # Errors
///
/// Returns any error from the status request, and [`CliError::Incomplete`] (pending, carrying the
/// last status) if `deadline` passes first.
pub async fn wait(
    client: &NsClient,
    job_id: &str,
    deadline: Option<std::time::Instant>,
) -> Result<Value, CliError> {
    let mut interval = std::time::Duration::from_secs(1);
    loop {
        let job_status = status(client, job_id).await?;
        if job_status["completed"] == Value::Bool(true) {
            return Ok(job_status);
        }
        let remaining =
            deadline.map(|deadline| deadline.saturating_duration_since(std::time::Instant::now()));
        if remaining.is_some_and(|remaining| remaining.is_zero()) {
            return Err(CliError::Incomplete {
                kind: crate::error::IncompleteKind::Pending,
                message: format!(
                    "job {job_id} is still running; rerun `netsuite-cli job wait {job_id}`"
                ),
                summary: job_status,
            });
        }
        tokio::time::sleep(remaining.map_or(interval, |remaining| interval.min(remaining))).await;
        interval = (interval * 3 / 2).min(std::time::Duration::from_secs(10));
    }
}

/// Lists the tasks of job `job_id`.
///
/// # Errors
///
/// Returns any error from the task-list request (see [`NsClient::request`]).
pub async fn tasks(client: &NsClient, job_id: &str) -> Result<Value, CliError> {
    let response = client
        .request(
            reqwest::Method::GET,
            &format!("/services/rest/async/v1/job/{job_id}/task/"),
            &[],
            &[],
            None,
        )
        .await?;
    Ok(response.body.unwrap_or(Value::Null))
}

/// Returns the result of a task of job `job_id`; with `task_id` of `None` the job must have
/// exactly one task.
///
/// # Errors
///
/// Returns [`CliError::Usage`] if `task_id` is `None` and the job does not have exactly one task.
/// Returns any error from the task-list or result request (see [`NsClient::request`]).
pub async fn result(
    client: &NsClient,
    job_id: &str,
    task_id: Option<String>,
) -> Result<Value, CliError> {
    let resolved_task_id = match task_id {
        Some(explicit_task_id) => explicit_task_id,
        None => resolve_single_task_id(client, job_id).await?,
    };
    let response = client
        .request(
            reqwest::Method::GET,
            &format!("/services/rest/async/v1/job/{job_id}/task/{resolved_task_id}/result"),
            &[],
            &[],
            None,
        )
        .await?;
    Ok(response.body.unwrap_or(Value::Null))
}

/// `job result` without `--task` is only unambiguous when the job has exactly one task;
/// otherwise the caller must disambiguate.
async fn resolve_single_task_id(client: &NsClient, job_id: &str) -> Result<String, CliError> {
    let task_list = tasks(client, job_id).await?;
    let task_ids = extract_task_ids(&task_list);
    match task_ids.as_slice() {
        [single_task_id] => Ok(single_task_id.clone()),
        _ => Err(CliError::Usage(format!(
            "job {job_id} has {} task(s) ({}); pass --task to select one",
            task_ids.len(),
            task_ids.join(", ")
        ))),
    }
}

/// The task-list schema only guarantees `links` with a self href ending in
/// `.../task/{taskId}`; `id` is a speculative convenience field some responses
/// omit, so it falls back to deriving the id from the self link's href.
pub(crate) fn extract_task_ids(task_list: &Value) -> Vec<String> {
    task_list["items"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(extract_task_id)
        .collect()
}

fn extract_task_id(item: &Value) -> Option<String> {
    if let Some(id) = item["id"].as_str() {
        return Some(id.to_string());
    }
    let href = self_link_href(item)?;
    let task_id = href.rsplit('/').next().unwrap_or_default();
    if task_id.is_empty() {
        None
    } else {
        Some(task_id.to_string())
    }
}

fn self_link_href(item: &Value) -> Option<&str> {
    let links = item["links"].as_array()?;
    let self_link = links
        .iter()
        .find(|link| link["rel"] == "self")
        .or_else(|| links.first())?;
    self_link["href"].as_str()
}

#[cfg(test)]
mod tests {
    use super::submit_headers;

    #[test]
    fn forces_async_prefer_first() {
        let headers = submit_headers(None, &[]);
        assert_eq!(
            headers,
            vec![("Prefer".to_string(), "respond-async".to_string())]
        );
    }

    #[test]
    fn appends_idempotency_key_then_caller_headers() {
        let extra = vec![(
            "Content-Type".to_string(),
            "application/vnd.oracle.resource+json; type=collection".to_string(),
        )];
        let headers = submit_headers(Some("abc-123"), &extra);
        assert_eq!(
            headers,
            vec![
                ("Prefer".to_string(), "respond-async".to_string()),
                (
                    "X-NetSuite-Idempotency-Key".to_string(),
                    "abc-123".to_string()
                ),
                (
                    "Content-Type".to_string(),
                    "application/vnd.oracle.resource+json; type=collection".to_string()
                ),
            ]
        );
    }
}
