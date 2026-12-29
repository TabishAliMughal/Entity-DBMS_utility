//! The newest published release, asked for only when the user checks. Nothing about the user is sent.

use dbms_core::{DbError, Result};

const LATEST: &str = "https://api.github.com/repos/TabishAliMughal/Entity-SQLViewer_utility/releases/latest";

/// Version of the newest release; `None` when there is none yet.
pub async fn latest_release() -> Result<Option<String>> {
    let failed = |e: reqwest::Error| DbError::Connect(e.to_string());
    let client = reqwest::Client::builder().user_agent("entity-dbms").build().map_err(failed)?;
    let response = client.get(LATEST).send().await.map_err(failed)?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let body = response.error_for_status().map_err(failed)?.text().await.map_err(failed)?;
    Ok(tag(&body))
}

fn tag(body: &str) -> Option<String> {
    let json: serde_json::Value = serde_json::from_str(body).ok()?;
    Some(json.get("tag_name")?.as_str()?.trim_start_matches('v').to_owned())
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_version_is_the_tag() {
        assert_eq!(super::tag(r#"{"tag_name":"v26.12.24"}"#).as_deref(), Some("26.12.24"));
        assert_eq!(super::tag("{}"), None);
    }
}
