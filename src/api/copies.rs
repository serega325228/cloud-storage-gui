use std::{collections::HashSet, time::Duration};

use anyhow::{Result, ensure};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::Client;

pub const PAGE_SIZE: usize = 100;
const STATUS_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Serialize)]
pub struct CopyRequest {
    pub request_id: String,
    pub node_ids: Vec<String>,
    pub parent_id: Option<String>,
    pub copy_index: bool,
}

impl CopyRequest {
    pub fn new(node_ids: Vec<String>, parent_id: Option<String>, copy_index: bool) -> Result<Self> {
        ensure!(
            (1..=100).contains(&node_ids.len())
                && node_ids.iter().collect::<HashSet<_>>().len() == node_ids.len(),
            "Choose 1–100 different shared items to copy."
        );
        Ok(Self {
            request_id: Uuid::new_v4().to_string(),
            node_ids,
            parent_id,
            copy_index,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Queued,
    Running,
    Completed,
    Failed,
    Canceled,
}

#[derive(PartialEq, Eq, Deserialize)]
pub struct Job {
    pub id: String,
    pub request_id: String,
    pub status: Status,
    pub completed_items: u32,
    pub total_items: u32,
    pub root_ids: Vec<String>,
    pub error_code: Option<String>,
}

impl Job {
    pub fn active(&self) -> bool {
        matches!(self.status, Status::Queued | Status::Running)
    }
}

impl Client {
    pub fn create_copy(&mut self, body: &CopyRequest) -> Result<Job> {
        let job: Job = self.json(self.request(Method::POST, &["copies"]).json(body))?;
        ensure!(
            job.request_id == body.request_id,
            "Unexpected copy request ID"
        );
        Ok(job)
    }

    pub fn copies(&mut self, offset: usize) -> Result<Vec<Job>> {
        let request = self
            .request(Method::GET, &["copies"])
            .query(&[("limit", PAGE_SIZE), ("offset", offset)])
            .timeout(STATUS_TIMEOUT);
        self.json(request)
    }

    pub fn copy_status(&mut self, job: &Job) -> Result<Job> {
        self.copy_update(Method::GET, job)
    }

    pub fn cancel_copy(&mut self, job: &Job) -> Result<Job> {
        self.copy_update(Method::DELETE, job)
    }

    fn copy_update(&mut self, method: Method, job: &Job) -> Result<Job> {
        let request = self
            .request(method, &["copies", &job.id])
            .timeout(STATUS_TIMEOUT);
        let updated: Job = self.json(request)?;
        ensure!(
            updated.id == job.id && updated.request_id == job.request_id,
            "Unexpected copy job"
        );
        Ok(updated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn retry_payload_preserves_order_key_and_explicit_root() {
        let request = CopyRequest::new(vec!["b".into(), "a".into()], None, false).unwrap();
        let expected = json!({
            "node_ids": ["b", "a"], "request_id": request.request_id,
            "parent_id": null, "copy_index": false
        });
        assert_eq!(serde_json::to_value(&request).unwrap(), expected);
        assert_eq!(
            Uuid::parse_str(&request.request_id)
                .unwrap()
                .get_version_num(),
            4
        );
        let next = CopyRequest::new(request.node_ids, None, true).unwrap();
        assert_ne!(request.request_id, next.request_id);
        assert_eq!(serde_json::to_value(next).unwrap()["copy_index"], true);
        let nested = CopyRequest::new(vec!["a".into()], Some("target".into()), false).unwrap();
        assert_eq!(serde_json::to_value(nested).unwrap()["parent_id"], "target");
    }

    #[test]
    fn invalid_source_sets_are_not_trimmed_or_deduplicated() {
        assert!(CopyRequest::new(vec![], None, true).is_err());
        assert!(CopyRequest::new(vec!["a".into(), "a".into()], None, false).is_err());
        let too_many = (0..101).map(|i| i.to_string()).collect();
        assert!(CopyRequest::new(too_many, None, true).is_err());
    }

    #[test]
    fn only_a_terminal_response_confirms_publication() {
        let mut response = json!({"id":"job", "request_id":"key", "status":"running",
            "completed_items":2, "total_items":2, "root_ids":[], "error_code":null});
        let running: Job = serde_json::from_value(response.clone()).unwrap();
        assert!(running.active());
        response["status"] = json!("completed");
        response["root_ids"] = json!(["copy"]);
        let done: Job = serde_json::from_value(response).unwrap();
        assert!(!done.active());
        assert_eq!(done.root_ids, ["copy"]);
    }
}
