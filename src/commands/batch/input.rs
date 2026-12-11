use serde_json::Value;

use super::journal::BatchOp;
use crate::error::CliError;

/// How many offending item indexes a validation error lists before eliding the rest.
const MAX_LISTED_INDEXES: usize = 5;

/// Parses record bodies for create/update/upsert. Accepts a JSON array of objects, a
/// `{"items": [...]}` collection body, a single object, or JSON Lines (one object per line).
///
/// # Errors
///
/// Returns [`CliError::Usage`] if the text is none of those shapes, holds a non-object item, or
/// holds no items.
pub fn parse_records(text: &str) -> Result<Vec<Value>, CliError> {
    let trimmed = text.trim();
    let items = match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Array(items)) => items,
        Ok(Value::Object(object)) => match object.get("items") {
            Some(Value::Array(items)) => items.clone(),
            _ => vec![Value::Object(object)],
        },
        Ok(_) => {
            return Err(CliError::Usage(
                "--data must be a JSON array of objects, {\"items\": [...]}, or JSON Lines".into(),
            ));
        }
        Err(_) => parse_json_lines(trimmed)?,
    };
    if items.is_empty() {
        return Err(CliError::Usage("--data holds no records".into()));
    }
    if let Some(index) = items.iter().position(|item| !item.is_object()) {
        return Err(CliError::Usage(format!(
            "--data item {index} is not a JSON object"
        )));
    }
    Ok(items)
}

fn parse_json_lines(text: &str) -> Result<Vec<Value>, CliError> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(line_index, line)| {
            serde_json::from_str(line).map_err(|parse_error| {
                CliError::Usage(format!(
                    "--data is not a JSON array, collection, or JSON Lines (line {}: {parse_error})",
                    line_index + 1
                ))
            })
        })
        .collect()
}

/// Parses record ids for delete: a JSON array of strings or numbers, or ids separated by commas,
/// spaces, or newlines. `eid:<externalId>` entries pass through unchanged.
///
/// # Errors
///
/// Returns [`CliError::Usage`] if a JSON array holds a non-scalar entry, or no ids are given.
pub fn parse_ids(text: &str) -> Result<Vec<String>, CliError> {
    let trimmed = text.trim();
    let ids: Vec<String> = if trimmed.starts_with('[') {
        let values: Vec<Value> = serde_json::from_str(trimmed).map_err(|parse_error| {
            CliError::Usage(format!("--ids is not a valid JSON array: {parse_error}"))
        })?;
        values
            .iter()
            .map(|value| match value {
                Value::String(id) => Ok(id.clone()),
                Value::Number(id) => Ok(id.to_string()),
                _ => Err(CliError::Usage(format!(
                    "--ids entries must be strings or numbers, got {value}"
                ))),
            })
            .collect::<Result<_, _>>()?
    } else {
        trimmed
            .split(|character: char| character == ',' || character.is_whitespace())
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .collect()
    };
    if ids.is_empty() {
        return Err(CliError::Usage("--ids holds no ids".into()));
    }
    Ok(ids)
}

/// Checks each record carries the key NetSuite needs to match it: `update` (PATCH) needs `id` or
/// `externalId`; `upsert` (PUT) needs `externalId`, and NetSuite rejects the whole batch
/// synchronously (`INVALID_CONTENT`) if any item lacks one.
///
/// # Errors
///
/// Returns [`CliError::Usage`] listing the first offending item indexes.
pub fn validate_records(op: BatchOp, records: &[Value]) -> Result<(), CliError> {
    let (is_missing, requirement): (fn(&Value) -> bool, &str) = match op {
        BatchOp::Update => (
            |item| item.get("id").is_none() && item.get("externalId").is_none(),
            "batch update items need an \"id\" or \"externalId\"",
        ),
        BatchOp::Upsert => (
            |item| item.get("externalId").is_none(),
            "batch upsert items need an \"externalId\"",
        ),
        BatchOp::Create | BatchOp::Delete => return Ok(()),
    };
    let offending: Vec<usize> = records
        .iter()
        .enumerate()
        .filter(|(_, item)| is_missing(item))
        .map(|(index, _)| index)
        .collect();
    if offending.is_empty() {
        return Ok(());
    }
    let listed: Vec<String> = offending
        .iter()
        .take(MAX_LISTED_INDEXES)
        .map(ToString::to_string)
        .collect();
    let more = offending.len().saturating_sub(MAX_LISTED_INDEXES);
    let suffix = if more > 0 {
        format!(" and {more} more")
    } else {
        String::new()
    };
    Err(CliError::Usage(format!(
        "{requirement}; missing at index {}{suffix}",
        listed.join(", ")
    )))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parses_array_collection_single_object_and_json_lines() {
        assert_eq!(
            parse_records(r#"[{"a":1},{"a":2}]"#).unwrap(),
            vec![json!({"a":1}), json!({"a":2})]
        );
        assert_eq!(
            parse_records(r#"{"items":[{"a":1}]}"#).unwrap(),
            vec![json!({"a":1})]
        );
        assert_eq!(parse_records(r#"{"a":1}"#).unwrap(), vec![json!({"a":1})]);
        assert_eq!(
            parse_records("{\"a\":1}\n\n{\"a\":2}\n").unwrap(),
            vec![json!({"a":1}), json!({"a":2})]
        );
    }

    #[test]
    fn rejects_empty_and_non_object_records() {
        assert!(matches!(parse_records("[]"), Err(CliError::Usage(_))));
        assert!(matches!(parse_records("[1]"), Err(CliError::Usage(_))));
        assert!(matches!(parse_records("{oops"), Err(CliError::Usage(_))));
    }

    #[test]
    fn parses_separated_and_json_ids() {
        assert_eq!(
            parse_ids("1, 2\n3 eid:X").unwrap(),
            vec!["1", "2", "3", "eid:X"]
        );
        assert_eq!(parse_ids(r#"[1,"eid:Y"]"#).unwrap(), vec!["1", "eid:Y"]);
        assert!(matches!(parse_ids(" , "), Err(CliError::Usage(_))));
    }

    #[test]
    fn upsert_requires_external_id_on_every_item() {
        let records = vec![json!({"externalId":"A"}), json!({"name":"no key"})];
        let error = validate_records(BatchOp::Upsert, &records).unwrap_err();
        assert!(error.to_string().contains("index 1"), "{error}");
        assert!(validate_records(BatchOp::Create, &records).is_ok());
    }

    #[test]
    fn update_accepts_id_or_external_id() {
        let records = vec![json!({"id":5}), json!({"externalId":"B"})];
        assert!(validate_records(BatchOp::Update, &records).is_ok());
        let error = validate_records(BatchOp::Update, &[json!({"name":"x"})]).unwrap_err();
        assert!(error.to_string().contains("index 0"), "{error}");
    }
}
