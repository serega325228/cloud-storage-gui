use std::time::Duration;

use anyhow::{Result, anyhow};
use reqwest::{Method, StatusCode, blocking::RequestBuilder};
use serde::Serialize;

use super::{Client, Hit};

impl Client {
    fn scoped_request(&self, query: &str, node_ids: &[&str], limit: u8) -> RequestBuilder {
        #[derive(Serialize)]
        struct Search<'a> {
            query: &'a str,
            node_ids: &'a [&'a str],
            limit: u8,
        }

        self.request(Method::POST, &["search", "scoped"])
            .timeout(Duration::from_secs(150))
            .json(&Search {
                query,
                node_ids,
                limit,
            })
    }

    pub fn search_scoped(&mut self, query: &str, node_ids: &[&str], limit: u8) -> Result<Vec<Hit>> {
        let request = self.scoped_request(query, node_ids, limit);
        self.json(request).map_err(|error| {
            let Some(status) = Self::status(&error) else {
                return error;
            };
            match scope_failure(status, &error.to_string()) {
                Some(message) => anyhow!(message),
                None => error,
            }
        })
    }
}

fn scope_failure(status: StatusCode, message: &str) -> Option<&'static str> {
    // The service returns a JSON error for revoked roots. On servers without
    // this route Axum instead returns a bare 404, with no error payload.
    match status {
        StatusCode::NOT_FOUND if message == "not found" => Some(
            "A location was deleted or access was removed. Use Choose locations to review your selection.",
        ),
        StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED => {
            Some(
                "This server does not support searching selected locations. Use Choose locations to review them or search one file from Details.",
            )
        }
        StatusCode::BAD_REQUEST if message == "search scope too large" => Some(
            "These locations contain over 4,096 items. Use Choose locations to select smaller folders.",
        ),
        // In particular, keep the service's explicit AI-disabled message.
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_search_sends_one_global_limit_and_no_file_filter() {
        let client = Client::new("https://example.org/storage").unwrap();
        let request = client
            .scoped_request("湖", &["folder", "nested", "file"], 1)
            .build()
            .unwrap();
        assert_eq!(request.method(), Method::POST);
        assert_eq!(request.url().path(), "/storage/search/scoped");
        let body: serde_json::Value =
            serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"query": "湖", "node_ids": ["folder", "nested", "file"], "limit": 1})
        );
    }

    #[test]
    fn missing_grants_are_not_missing_routes_or_disabled_ai() {
        let revoked = scope_failure(StatusCode::NOT_FOUND, "not found").unwrap();
        let unsupported =
            scope_failure(StatusCode::NOT_FOUND, "Server returned 404 Not Found").unwrap();
        assert!(revoked.contains("access"));
        assert!(unsupported.contains("not support"));
        assert_eq!(
            scope_failure(StatusCode::METHOD_NOT_ALLOWED, ""),
            Some(unsupported)
        );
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
