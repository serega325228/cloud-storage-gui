use std::time::Duration;

use anyhow::{Result, anyhow, ensure};
use reqwest::{Method, StatusCode, blocking::RequestBuilder};
use serde::Serialize;

use super::{Client, SearchPage, validate_limit};

#[derive(Serialize)]
struct Search<'a> {
    query: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    node_ids: Option<&'a [&'a str]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_limit: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cursor: Option<&'a str>,
}

impl Client {
    pub fn search(
        &mut self,
        query: &str,
        file_id: Option<&str>,
        source_limit: Option<u8>,
        cursor: Option<&str>,
    ) -> Result<SearchPage> {
        self.search_page(Search {
            query,
            file_id,
            node_ids: None,
            source_limit,
            cursor,
        })
    }

    pub fn search_scoped(
        &mut self,
        query: &str,
        node_ids: &[&str],
        source_limit: Option<u8>,
        cursor: Option<&str>,
    ) -> Result<SearchPage> {
        self.search_page(Search {
            query,
            file_id: None,
            node_ids: Some(node_ids),
            source_limit,
            cursor,
        })
    }

    fn search_request(&self, search: &Search<'_>) -> Result<RequestBuilder> {
        validate_limit(search.source_limit)?;
        ensure!(
            search.query.len() <= 4096,
            "Searches can be at most 4096 bytes"
        );
        if let Some(ids) = search.node_ids {
            ensure!((1..=100).contains(&ids.len()), "Choose 1–100 locations");
        }
        Ok(self
            .request(Method::POST, &["v2", "search"])
            .timeout(Duration::from_secs(150))
            .json(search))
    }

    fn search_page(&mut self, search: Search<'_>) -> Result<SearchPage> {
        let request = self.search_request(&search)?;
        let page: SearchPage = self.json(request).map_err(research_error)?;
        ensure!(
            page.hits.iter().all(|hit| hit.rank > 0),
            "Invalid search rank from the storage server"
        );
        Ok(page)
    }
}

const UPGRADE: &str = "This server does not support the new Content search and File chat. Ask the administrator to upgrade the server.";

pub(super) fn research_error(error: anyhow::Error) -> anyhow::Error {
    let Some(status) = Client::status(&error) else {
        return error;
    };
    match scope_failure(status, &error.to_string()) {
        // A missing route is not a revoked grant. Do not expose it as one.
        Some(UPGRADE) => anyhow!(UPGRADE),
        Some(message) => error.context(message),
        None => error,
    }
}

fn scope_failure(status: StatusCode, message: &str) -> Option<&'static str> {
    match status {
        StatusCode::NOT_FOUND if message == "not found" => {
            Some("A file or location was deleted or access was removed. Review your selection.")
        }
        StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED => {
            Some(UPGRADE)
        }
        StatusCode::BAD_REQUEST if message == "search scope too large" => Some(
            "These locations contain over 4,096 items. Use Choose locations to select smaller folders.",
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn search_repeats_scope_and_optional_file_limit_on_later_pages() {
        let client = Client::new("https://example.org/storage").unwrap();
        let ids = ["folder", "nested", "file"];
        for (file_id, node_ids, filter) in [
            (None, None, json!({})),
            (Some("file"), None, json!({"file_id": "file"})),
            (None, Some(ids.as_slice()), json!({"node_ids": ids})),
        ] {
            for source_limit in [None, Some(1), Some(20)] {
                for cursor in [None, Some("opaque")] {
                    let search = Search {
                        query: "湖",
                        file_id,
                        node_ids,
                        source_limit,
                        cursor,
                    };
                    let request = client.search_request(&search).unwrap().build().unwrap();
                    assert_eq!(request.method(), Method::POST);
                    assert_eq!(request.url().path(), "/storage/v2/search");
                    let body: Value =
                        serde_json::from_slice(request.body().unwrap().as_bytes().unwrap())
                            .unwrap();
                    let mut expected = filter.clone();
                    expected["query"] = json!("湖");
                    if let Some(n) = source_limit {
                        expected["source_limit"] = json!(n);
                    }
                    if let Some(token) = cursor {
                        expected["cursor"] = json!(token);
                    }
                    assert_eq!(body, expected);
                }
            }
        }
    }

    #[test]
    fn invalid_limits_and_empty_selections_never_become_global_searches() {
        let client = Client::new("https://example.org").unwrap();
        let mut search = Search {
            query: "query",
            file_id: None,
            node_ids: Some(&[]),
            source_limit: None,
            cursor: None,
        };
        assert!(client.search_request(&search).is_err());
        search.node_ids = None;
        for n in [0, 21] {
            search.source_limit = Some(n);
            assert!(client.search_request(&search).is_err());
        }
    }

    #[test]
    fn search_reads_global_ranks_and_nullable_cursor() {
        for cursor in [Some("opaque"), None] {
            let page: SearchPage = serde_json::from_value(json!({
                "hits": [{"file_id":"a", "name":"notes", "text":"湖", "score":0.8, "rank":21}],
                "next_cursor": cursor
            }))
            .unwrap();
            assert_eq!(page.hits[0].rank, 21);
            assert_eq!(page.next_cursor.as_deref(), cursor);
        }
    }

    #[test]
    fn missing_grants_are_not_missing_routes_or_disabled_ai() {
        let revoked = scope_failure(StatusCode::NOT_FOUND, "not found").unwrap();
        let unsupported =
            scope_failure(StatusCode::NOT_FOUND, "Server returned 404 Not Found").unwrap();
        assert!(revoked.contains("access"));
        assert!(unsupported.contains("upgrade"));
        assert_eq!(
            scope_failure(StatusCode::METHOD_NOT_ALLOWED, ""),
            Some(unsupported)
        );
        assert!(scope_failure(StatusCode::CONFLICT, "search expired or changed").is_none());
        assert!(
            scope_failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "AI is disabled on this server"
            )
            .is_none()
        );
        assert!(
            scope_failure(StatusCode::BAD_REQUEST, "search scope too large")
                .unwrap()
                .contains("smaller")
        );
    }
}
