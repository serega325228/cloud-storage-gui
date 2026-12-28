use std::time::Duration;

use anyhow::{Result, ensure};
use reqwest::{Method, StatusCode, blocking::RequestBuilder};
use serde::Serialize;

use super::{
    Client, SearchPage, SourceLimit,
    transport::{Capabilities, HttpFailure},
};

#[derive(Serialize)]
struct Search<'a> {
    query: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    node_ids: Option<&'a [&'a str]>,
    source_limit: SourceLimit,
    #[serde(skip_serializing_if = "Option::is_none")]
    cursor: Option<&'a str>,
}

impl Client {
    pub fn search(
        &mut self,
        query: &str,
        file_id: Option<&str>,
        source_limit: SourceLimit,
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
        source_limit: SourceLimit,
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
        let page: SearchPage = self.json(request).map_err(|error| {
            research_error(
                error,
                Operation::Search {
                    continuation: search.cursor.is_some(),
                },
                search.file_id.is_some() || search.node_ids.is_some(),
                &self.capabilities,
            )
        })?;
        ensure!(
            page.hits.iter().all(|hit| hit.rank > 0),
            "Invalid search rank from the storage server"
        );
        Ok(page)
    }
}

#[derive(Clone, Copy)]
pub(super) enum Operation {
    Search { continuation: bool },
    Chat,
}

#[derive(Debug, PartialEq)]
pub(crate) enum SearchRecovery {
    ReviewScope,
    Restart,
}

impl std::fmt::Display for SearchRecovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ReviewScope => {
                "A file or location was deleted or access was removed. Review your selection."
            }
            Self::Restart => "Results changed or expired. Search again to see the latest matches.",
        })
    }
}

pub(super) fn research_error(
    mut error: anyhow::Error,
    operation: Operation,
    scoped: bool,
    capabilities: &Capabilities,
) -> anyhow::Error {
    let Some(failure) = error.downcast_mut::<HttpFailure>() else {
        return error;
    };
    let (path, supported) = match operation {
        Operation::Search { .. } => ("/v2/search", capabilities.search_v2),
        Operation::Chat => ("/v2/chat", capabilities.chat_v2),
    };
    // Notices display the entire anyhow chain. Replace untrusted server text,
    // keeping status and code available even through a typed recovery context.
    let status = failure.status.as_u16();
    let code = failure.code.as_deref();
    let legacy = code.is_none().then_some(failure.message.as_str());
    let message = match failure.status {
        StatusCode::NOT_FOUND | StatusCode::FORBIDDEN
            if code == Some("scope_unavailable") || (scoped && legacy == Some("not found")) =>
        {
            failure.message = format!("POST {path} · HTTP {status}");
            return error.context(SearchRecovery::ReviewScope);
        }
        StatusCode::CONFLICT
            if matches!(operation, Operation::Search { continuation: true })
                && (code == Some("search_restart")
                    || legacy == Some("search expired or changed; restart search")) =>
        {
            failure.message = format!("POST {path} · HTTP {status}");
            return error.context(SearchRecovery::Restart);
        }
        StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED => {
            if supported == Some(false) {
                "The server reports this operation is unsupported. Check the private API address, proxy mapping and server version."
            } else {
                "Check the private API address, proxy mapping and server version."
            }
        }
        StatusCode::BAD_REQUEST if legacy == Some("search scope too large") => {
            "These locations contain over 4,096 items. Use Choose locations to select smaller folders."
        }
        StatusCode::SERVICE_UNAVAILABLE
            if code == Some("ai_disabled")
                || legacy == Some("AI is disabled on this server")
                || (code.is_none() && capabilities.ai_enabled == Some(false)) =>
        {
            "AI is disabled on this server."
        }
        StatusCode::BAD_GATEWAY
            if code == Some("provider_unavailable") || legacy == Some("Bad Gateway") =>
        {
            "The AI provider is unavailable. Try again later."
        }
        StatusCode::UNAUTHORIZED => "Sign in again to continue.",
        StatusCode::FORBIDDEN => "Access denied. Check your permissions.",
        _ => "The request failed.",
    };
    failure.message = format!("POST {path} · HTTP {status}. {message}");
    error
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn search_repeats_scope_and_file_limit_on_later_pages() {
        let client = Client::new("https://example.org/storage").unwrap();
        let ids = ["folder", "nested", "file"];
        for (file_id, node_ids, filter) in [
            (None, None, json!({})),
            (Some("file"), None, json!({"file_id": "file"})),
            (None, Some(ids.as_slice()), json!({"node_ids": ids})),
        ] {
            for n in [1, 2, 5, 20] {
                let source_limit = SourceLimit::try_from(n).unwrap();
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
                    expected["source_limit"] = json!(n);
                    if let Some(token) = cursor {
                        expected["cursor"] = json!(token);
                    }
                    assert_eq!(body, expected);
                }
            }
        }
    }

    #[test]
    fn empty_selections_never_become_global_searches() {
        let client = Client::new("https://example.org").unwrap();
        let search = Search {
            query: "query",
            file_id: None,
            node_ids: Some(&[]),
            source_limit: SourceLimit(5),
            cursor: None,
        };
        assert!(client.search_request(&search).is_err());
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

    fn classify(
        status: StatusCode,
        body: &str,
        operation: Operation,
        scoped: bool,
    ) -> anyhow::Error {
        research_error(
            HttpFailure::read(status, body.as_bytes()).into(),
            operation,
            scoped,
            &Capabilities::default(),
        )
    }

    const MORE: Operation = Operation::Search { continuation: true };

    #[test]
    fn proxy_errors_never_invalidate_a_selection_or_echo_a_body() {
        for (operation, route) in [(MORE, "/v2/search"), (Operation::Chat, "/v2/chat")] {
            for (status, body) in [
                (404, ""),
                (404, "<html>private</html>"),
                (404, r#"{"error":"not found","code":"route_not_found"}"#),
                (405, r#"{"error":"sensitive question"}"#),
                (501, ""),
            ] {
                let status = StatusCode::from_u16(status).unwrap();
                let error = classify(status, body, operation, true);
                let notice = format!("{error:#}");
                assert!(notice.contains(&format!("POST {route} · HTTP {}", status.as_u16())));
                assert!(notice.contains("proxy"));
                assert!(!notice.contains("unsupported"));
                assert!(!notice.contains("sensitive question"));
                assert!(!notice.contains("html"));
                assert!(!error.is::<SearchRecovery>());
                assert_eq!(Client::status(&error), Some(status));
            }
        }
    }

    #[test]
    fn capability_hints_are_operation_specific_and_do_not_override_actual_failures() {
        let capabilities: Capabilities = serde_json::from_value(json!({
            "chat_v2": false,
            "ai_enabled": false,
            "node_metadata": true,
        }))
        .unwrap();
        let classify = |operation, status, body: &str| {
            research_error(
                HttpFailure::read(status, body.as_bytes()).into(),
                operation,
                false,
                &capabilities,
            )
            .to_string()
        };
        assert!(classify(Operation::Chat, StatusCode::NOT_FOUND, "").contains("unsupported"));
        assert!(!classify(MORE, StatusCode::NOT_FOUND, "").contains("unsupported"));
        assert!(classify(MORE, StatusCode::SERVICE_UNAVAILABLE, "").contains("disabled"));
        assert!(
            classify(
                Operation::Chat,
                StatusCode::BAD_GATEWAY,
                r#"{"code":"provider_unavailable"}"#
            )
            .contains("provider")
        );
    }

    #[test]
    fn only_confirmed_loss_or_expiry_changes_paging() {
        for body in [
            r#"{"code":"scope_unavailable","error":"private data"}"#,
            r#"{"error":"not found"}"#,
        ] {
            let error = classify(StatusCode::NOT_FOUND, body, MORE, true);
            assert_eq!(error.downcast_ref(), Some(&SearchRecovery::ReviewScope));
            assert_eq!(Client::status(&error), Some(StatusCode::NOT_FOUND));
            assert!(!format!("{error:#}").contains("private data"));
        }
        assert!(
            !classify(
                StatusCode::NOT_FOUND,
                r#"{"error":"not found"}"#,
                MORE,
                false
            )
            .is::<SearchRecovery>()
        );
        assert!(!classify(StatusCode::FORBIDDEN, "", MORE, true).is::<SearchRecovery>());
        assert!(!classify(StatusCode::CONFLICT, "", MORE, true).is::<SearchRecovery>());
        let legacy = classify(
            StatusCode::CONFLICT,
            r#"{"error":"search expired or changed; restart search"}"#,
            MORE,
            true,
        );
        assert_eq!(legacy.downcast_ref(), Some(&SearchRecovery::Restart));
        let body = r#"{"code":"search_restart","error":"private data"}"#;
        let error = classify(StatusCode::CONFLICT, body, MORE, false);
        assert_eq!(error.downcast_ref(), Some(&SearchRecovery::Restart));
        assert_eq!(Client::code(&error), Some("search_restart"));
        for operation in [
            Operation::Search {
                continuation: false,
            },
            Operation::Chat,
        ] {
            assert!(!classify(StatusCode::CONFLICT, body, operation, true).is::<SearchRecovery>());
        }
    }

    #[test]
    fn ai_and_request_errors_are_distinct_from_missing_routes() {
        for (status, body, hint) in [
            (503, r#"{"code":"ai_disabled"}"#, "disabled"),
            (
                503,
                r#"{"error":"AI is disabled on this server"}"#,
                "disabled",
            ),
            (502, r#"{"code":"provider_unavailable"}"#, "provider"),
            (400, r#"{"error":"search scope too large"}"#, "smaller"),
            (401, r#"{"error":"private data"}"#, "Sign in"),
        ] {
            let error = classify(
                StatusCode::from_u16(status).unwrap(),
                body,
                Operation::Chat,
                true,
            );
            let notice = format!("{error:#}");
            assert!(notice.contains(hint));
            assert!(!notice.contains("private data"));
            assert!(!notice.contains("proxy"));
        }
    }
}
