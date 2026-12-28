pub(crate) mod copies;
pub(crate) mod links;
mod scope;
mod transfer;
mod transport;

use std::time::Duration;

use anyhow::{Result, ensure};
use reqwest::{Method, StatusCode, header::CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use serde_json::json;

pub(crate) use scope::SearchRecovery;
pub use transport::Client;
pub(crate) use transport::LogoutScope;

#[derive(Clone, Deserialize)]
pub struct Account {
    pub username: String,
    pub user_id: String,
}

#[derive(Clone, Deserialize)]
pub struct Device {
    pub session_id: String,
    pub current: bool,
    pub created_at: String,
    pub expires_at: String,
}

#[derive(Clone, Deserialize)]
pub struct Node {
    pub id: String,
    pub owner_id: String,
    pub owner_username: Option<String>,
    pub parent_id: Option<String>,
    pub name: String,
    pub kind: String,
    pub size: Option<u64>,
    pub folder_size_bytes: Option<u64>,
    pub complete: bool,
    pub created_at: String,
    pub index_method: Option<String>,
    pub index_status: String,
    pub index_error: Option<String>,
}

#[derive(Clone, Deserialize)]
pub struct Recipient {
    pub user_id: String,
    pub username: String,
}

#[derive(Clone)]
pub struct Turn {
    pub question: String,
    pub answer: String,
}

#[derive(Clone, Deserialize)]
pub struct Hit {
    // Chat citations use response order rather than a global search rank.
    #[serde(default)]
    pub rank: u64,
    pub file_id: String,
    pub name: String,
    pub text: String,
    pub score: f32,
}

#[derive(Deserialize)]
pub struct SearchPage {
    pub hits: Vec<Hit>,
    pub next_cursor: Option<String>,
}

#[derive(Clone, Deserialize)]
pub struct Reply {
    pub answer: String,
    pub sources: Vec<Hit>,
    pub context_limited: bool,
}

impl Client {
    pub fn list(&mut self, parent: Option<&str>) -> Result<Vec<Node>> {
        let mut request = self.request(Method::GET, &["nodes"]);
        if let Some(id) = parent {
            request = request.query(&[("parent_id", id)]);
        }
        self.json(request)
    }

    pub fn details(&mut self, id: &str) -> Result<Node> {
        self.json(self.request(Method::GET, &["nodes", id]))
    }

    pub fn folder(&mut self, parent: Option<&str>, name: &str) -> Result<Node> {
        let request = self.request(Method::POST, &["folders"]);
        self.json(request.json(&json!({"parent_id": parent, "name": name})))
    }

    pub fn create_file(
        &mut self,
        parent: Option<&str>,
        name: &str,
        size: u64,
        index: bool,
    ) -> Result<Node> {
        let request = self.request(Method::POST, &["files"]);
        self.json(request.json(&json!({
            "parent_id": parent, "name": name, "size": size, "index": index
        })))
    }

    pub fn rename(&mut self, id: &str, name: &str) -> Result<Node> {
        let request = self.request(Method::PATCH, &["nodes", id]);
        self.json(request.json(&json!({"name": name})))
    }

    fn move_request(&self, id: &str, parent: Option<&str>) -> reqwest::blocking::RequestBuilder {
        // Unlike a rename, moving to the root requires an explicit null.
        self.request(Method::PATCH, &["nodes", id])
            .json(&json!({"parent_id": parent}))
    }

    pub fn move_to(&mut self, id: &str, parent: Option<&str>) -> Result<Node> {
        self.json(self.move_request(id, parent))
    }

    fn delete_request(&self, id: &str, recursive: bool) -> reqwest::blocking::RequestBuilder {
        let request = self.request(Method::DELETE, &["nodes", id]);
        if recursive {
            request.query(&[("recursive", true)])
        } else {
            request
        }
    }

    fn delete_node(&mut self, id: &str, recursive: bool) -> Result<()> {
        let response = self.send(self.delete_request(id, recursive))?;
        ensure!(
            response.status() == StatusCode::NO_CONTENT,
            "The storage server did not confirm the deletion"
        );
        Ok(())
    }

    pub fn delete(&mut self, id: &str) -> Result<()> {
        self.delete_node(id, false)
    }

    pub(crate) fn delete_folder(&mut self, id: &str) -> Result<()> {
        self.delete_node(id, true)
    }

    pub fn shares(&mut self, id: &str) -> Result<Vec<Recipient>> {
        self.json(self.request(Method::GET, &["nodes", id, "shares"]))
    }

    pub fn share(&mut self, id: &str, username: &str) -> Result<Recipient> {
        let request = self.request(Method::POST, &["nodes", id, "shares"]);
        self.json(request.json(&json!({"username": username})))
    }

    pub fn unshare(&mut self, id: &str, user_id: &str) -> Result<()> {
        self.send(self.request(Method::DELETE, &["nodes", id, "shares", user_id]))?;
        Ok(())
    }

    pub fn index_method(&mut self, name: &str) -> Result<Option<String>> {
        #[derive(Deserialize)]
        struct Suggestion {
            index_method: Option<String>,
        }
        let request = self.request(Method::GET, &["files", "index-method"]);
        let suggestion: Suggestion = self.json(request.query(&[("name", name)]))?;
        Ok(suggestion.index_method)
    }

    pub fn index(&mut self, id: &str) -> Result<()> {
        self.send(self.request(Method::POST, &["files", id, "index"]))?;
        Ok(())
    }

    pub fn chat(
        &mut self,
        query: &str,
        file: Option<&str>,
        limit: SourceLimit,
        history: &[Turn],
    ) -> Result<Reply> {
        let request = self
            .request(Method::POST, &["v2", "chat"])
            .timeout(Duration::from_secs(270))
            .header(CONTENT_TYPE, "application/json")
            .body(chat_body(query, file, limit, history)?);
        self.json(request).map_err(|error| {
            scope::research_error(
                error,
                scope::Operation::Chat,
                file.is_some(),
                &self.capabilities,
            )
        })
    }
}

#[derive(Clone, Copy, Serialize)]
pub struct SourceLimit(u8);

impl TryFrom<i32> for SourceLimit {
    type Error = &'static str;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match value {
            1..=20 => Ok(Self(value as u8)),
            _ => Err("Choose a maximum of 1–20 files."),
        }
    }
}

fn chat_body(
    query: &str,
    file_id: Option<&str>,
    source_limit: SourceLimit,
    history: &[Turn],
) -> Result<Vec<u8>> {
    #[derive(Serialize)]
    struct Exchange<'a> {
        question: &'a str,
        answer: &'a str,
    }
    #[derive(Serialize)]
    struct Chat<'a> {
        query: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        file_id: Option<&'a str>,
        source_limit: SourceLimit,
        history: &'a [Exchange<'a>],
    }

    ensure!(query.len() <= 4096, "Questions can be at most 4096 bytes");
    let recent = &history[history.len().saturating_sub(8)..];
    let turns: Vec<_> = recent
        .iter()
        .map(|turn| {
            let question = &turn.question[..turn.question.floor_char_boundary(4096)];
            let answer = &turn.answer[..turn.answer.floor_char_boundary(4096 - question.len())];
            Exchange { question, answer }
        })
        .collect();
    let mut chat = Chat {
        query,
        file_id,
        source_limit,
        history: &turns,
    };
    // JSON escaping can exceed the server's overall body limit even if each
    // individual turn fits. Discard oldest context before sending the query.
    let mut body = Vec::new();
    loop {
        serde_json::to_writer(&mut body, &chat)?;
        if body.len() <= 64 * 1024 {
            return Ok(body);
        }
        ensure!(!chat.history.is_empty(), "This question is too large");
        chat.history = &chat.history[1..];
        body.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_patch_individual_nodes_with_an_explicit_parent_even_at_root() {
        let client = Client::new("https://example.org/storage").unwrap();
        for parent in [None, Some("target")] {
            let request = client.move_request("source", parent).build().unwrap();
            assert_eq!(request.method(), Method::PATCH);
            assert_eq!(request.url().path(), "/storage/nodes/source");
            let body: serde_json::Value =
                serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
            assert_eq!(body, json!({"parent_id": parent}));
        }
    }

    #[test]
    fn node_delete_uses_recursive_query_only_for_confirmed_folders() {
        let client = Client::new("https://example.org/storage").unwrap();
        for (recursive, query) in [(false, None), (true, Some("recursive=true"))] {
            let request = client.delete_request("root", recursive).build().unwrap();
            assert_eq!(request.method(), Method::DELETE);
            assert_eq!(request.url().path(), "/storage/nodes/root");
            assert_eq!(request.url().query(), query);
            assert!(request.body().is_none());
        }
    }

    #[test]
    fn source_limit_rejects_invalid_values_before_narrowing() {
        for n in [-255, 0, 21, 257] {
            assert!(SourceLimit::try_from(n).is_err());
        }
    }

    #[test]
    fn chat_always_sends_the_file_limit() {
        for file in [None, Some("file")] {
            for n in [1, 5, 20] {
                let limit = SourceLimit::try_from(n).unwrap();
                let body = chat_body("湖", file, limit, &[]).unwrap();
                let mut expected = json!({"query": "湖", "history": [], "source_limit": n});
                if let Some(id) = file {
                    expected["file_id"] = json!(id);
                }
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                    expected
                );
            }
        }
        assert!(chat_body(&"é".repeat(2049), None, SourceLimit(5), &[]).is_err());
    }

    #[test]
    fn chat_decodes_unranked_sources_and_context_warning() {
        let reply: Reply = serde_json::from_value(json!({
            "answer": "[1]", "context_limited": true,
            "sources": [{"file_id":"a", "name":"notes", "text":"湖", "score":0.8}]
        }))
        .unwrap();
        assert!(reply.context_limited);
        assert_eq!(reply.sources[0].text, "湖");
    }

    #[test]
    fn history_keeps_recent_turns_without_splitting_utf8() {
        let history: Vec<_> = (0..10)
            .map(|i| Turn {
                question: i.to_string(),
                answer: "é".repeat(2048),
            })
            .collect();
        let body = chat_body("next", None, SourceLimit(5), &history).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let turns = json["history"].as_array().unwrap();
        assert_eq!(turns.len(), 8);
        assert_eq!(turns[0]["question"], "2");
        assert_eq!(turns[7]["question"], "9");
        assert_eq!(turns[7]["answer"], "é".repeat(2047));
    }

    #[test]
    fn escaped_history_fits_the_http_body_limit() {
        let history: Vec<_> = (0..8)
            .map(|i| Turn {
                question: i.to_string(),
                answer: "\n".repeat(4095),
            })
            .collect();
        let body = chat_body("next", None, SourceLimit(5), &history).unwrap();
        assert!(body.len() <= 64 * 1024);
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["history"][0]["question"], "1");
        assert_eq!(json["history"][6]["question"], "7");
    }
}
