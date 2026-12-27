use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use reqwest::StatusCode;
use slint::{Model, ModelRc, VecModel};

use super::{Drive, Trail};
use crate::{
    Action, CopyRow, Display, Page, Panel,
    api::{
        Client,
        copies::{CopyRequest, Job, PAGE_SIZE, Status},
    },
    presentation::model,
};

const INTERVAL: Duration = Duration::from_secs(2);
const BACKOFF: Duration = Duration::from_secs(15);
const RETRY_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);
const RECENT: usize = 25;
const UNSUPPORTED: &str =
    "This server doesn’t support copies. Update the server to use this feature.";

// A lost POST response is not a failed job. Until reconciliation, the only
// safe mutation is to replay this exact request within the key retention window.
struct Submission {
    body: CopyRequest,
    since: Instant,
}

impl Submission {
    fn new(body: CopyRequest) -> Self {
        Self {
            body,
            since: Instant::now(),
        }
    }

    fn row(&self) -> CopyRow {
        CopyRow {
            id: self.body.request_id.as_str().into(),
            title: "Not confirmed".into(),
            count: item_count(self.body.node_ids.len()),
            detail: "The server may have started this copy. Refresh or retry the same request."
                .into(),
            failed: true,
            retryable: true,
            ..Default::default()
        }
    }
}

struct Tracked {
    job: Job,
    // Only the submitting session can retry a terminal job: the list endpoint
    // deliberately returns neither source IDs nor the chosen destination.
    request: Option<CopyRequest>,
    canceling: bool,
}

fn item_count(n: usize) -> slint::SharedString {
    if n == 1 {
        "1 item".into()
    } else {
        format!("{n} items").into()
    }
}

fn failure(code: Option<&str>) -> &'static str {
    match code {
        Some("unavailable") => {
            "A source or destination changed or is no longer available. Check access before retrying."
        }
        Some("capacity") => {
            "The server needs more storage space. Free up space or copy fewer items."
        }
        Some("conflict") => {
            "Too many names conflict in the destination. Choose another folder or rename existing items."
        }
        Some("interrupted") => "The server stopped before the copy finished. Try again.",
        Some("storage") => "The server couldn’t save the copy. Try again later.",
        _ => "The server couldn’t finish the copy. Check access and try again.",
    }
}

impl Tracked {
    fn new(job: Job, request: Option<CopyRequest>) -> Self {
        Self {
            request: request.filter(|_| job.status != Status::Completed),
            job,
            canceling: false,
        }
    }

    fn update(&mut self, job: Job, cancel: bool) -> bool {
        let completed = self.job.active() && job.status == Status::Completed;
        self.canceling = job.active() && (cancel || self.canceling);
        if completed {
            self.request = None;
        }
        self.job = job;
        completed
    }

    fn row(&self) -> CopyRow {
        let job = &self.job;
        let title = match job.status {
            _ if self.canceling => "Cancel requested",
            Status::Queued => "Queued",
            Status::Running => "Copying",
            Status::Completed => "Completed",
            Status::Canceled => "Canceled",
            Status::Failed => "Copy failed",
        };
        let detail = match job.status {
            Status::Failed => failure(job.error_code.as_deref()),
            Status::Canceled => "No copies were saved.",
            _ => "",
        };
        let retry = matches!(job.status, Status::Failed | Status::Canceled);
        let detail = if retry && self.request.is_none() {
            format!("{detail} Select the items again in Shared with me to retry.").into()
        } else {
            detail.into()
        };
        CopyRow {
            id: job.id.as_str().into(),
            title: title.into(),
            detail,
            count: if job.active() {
                format!(
                    "{} of {}",
                    job.completed_items,
                    item_count(job.total_items as usize)
                )
                .into()
            } else {
                item_count(job.total_items as usize)
            },
            progress: job.completed_items as f32 / job.total_items.max(1) as f32,
            active: job.active(),
            cancelable: job.active() && !self.canceling,
            completed: job.status == Status::Completed,
            failed: job.status == Status::Failed,
            retryable: retry && self.request.is_some(),
        }
    }
}

pub(super) struct Copies {
    jobs: Vec<Tracked>,
    uncertain: Vec<Submission>,
    page: Option<usize>,
    cursor: usize,
    due: Instant,
}

impl Default for Copies {
    fn default() -> Self {
        Self {
            jobs: Vec::new(),
            uncertain: Vec::new(),
            page: Some(0),
            cursor: 0,
            due: Instant::now(),
        }
    }
}

impl Copies {
    fn active_count(&self) -> i32 {
        self.jobs.iter().filter(|j| j.job.active()).count() as i32
    }

    fn publish(&self, display: &Display) {
        let rows: Vec<_> = self
            .uncertain
            .iter()
            .map(Submission::row)
            .chain(self.jobs.iter().map(Tracked::row))
            .collect();
        let active = self.active_count();
        display.update(move |ui| {
            ui.set_active_copies(active);
            ui.set_copy_jobs(ModelRc::new(VecModel::from(rows)));
        });
    }

    fn next_active(&mut self) -> Option<usize> {
        let n = self.jobs.len();
        let i = (0..n)
            .map(|k| (self.cursor + k) % n)
            .find(|&i| self.jobs[i].job.active())?;
        self.cursor = i + 1;
        Some(i)
    }

    fn retry(&mut self, id: &str) -> Result<Submission> {
        if let Some(i) = self.uncertain.iter().position(|s| s.body.request_id == id) {
            ensure!(
                self.uncertain[i].since.elapsed() < RETRY_WINDOW,
                "It’s too late to retry safely. Check My files before making another copy."
            );
            return Ok(self.uncertain.remove(i));
        }
        let previous = self
            .jobs
            .iter_mut()
            .find(|j| j.job.id == id && matches!(j.job.status, Status::Failed | Status::Canceled))
            .and_then(|j| j.request.take())
            .context("Select the shared items again to start a new copy.")?;
        // A terminal result is immutable. A deliberate restart needs a new key.
        Ok(Submission::new(CopyRequest::new(
            previous.node_ids,
            previous.parent_id,
            previous.copy_index,
        )?))
    }

    fn merge(&mut self, offset: usize, jobs: Vec<Job>) -> bool {
        self.page = (jobs.len() == PAGE_SIZE && offset < 10_000).then_some(offset + PAGE_SIZE);
        if offset == 0 {
            self.jobs.retain(|tracked| {
                tracked.job.active() || jobs.iter().take(RECENT).any(|job| job.id == tracked.job.id)
            });
        }
        let mut completed = false;
        for (i, job) in jobs.into_iter().enumerate() {
            if let Some(existing) = self.jobs.iter_mut().find(|j| j.job.id == job.id) {
                completed |= existing.update(job, false);
                continue;
            }
            let request = self
                .uncertain
                .iter()
                .position(|s| s.body.request_id == job.request_id)
                .map(|index| self.uncertain.remove(index).body);
            if request.is_none() && !job.active() && offset + i >= RECENT {
                continue;
            }
            completed |= request.is_some() && job.status == Status::Completed;
            let index = (offset + i).min(self.jobs.len());
            self.jobs.insert(index, Tracked::new(job, request));
        }
        completed
    }
}

impl Drive {
    pub fn copy_timeout(&self) -> Option<Duration> {
        let copies = &self.copies;
        (copies.page.is_some() || copies.jobs.iter().any(|j| j.job.active()))
            .then(|| copies.due.saturating_duration_since(Instant::now()))
    }

    // The worker waits on its request channel, never on a copy. Process at most
    // one status request per wake-up and yield to queued user actions.
    pub fn poll_copies(&mut self, display: &Display) {
        let mut polling = None;
        let result = if let Some(offset) = self.copies.page {
            self.api.copies(offset).map(|page| {
                let completed = self.copies.merge(offset, page);
                self.copies.publish(display);
                completed
            })
        } else if let Some(i) = self.copies.next_active() {
            polling = Some(i);
            self.api
                .copy_status(&self.copies.jobs[i].job)
                .map(|job| self.update_copy(display, i, job, false))
        } else {
            return;
        };
        let (delay, error) = match result {
            Ok(completed) => {
                let message = if completed {
                    self.copies_finished(display)
                } else {
                    ""
                };
                (INTERVAL, message)
            }
            Err(err)
                if matches!(
                    Client::status(&err),
                    Some(
                        StatusCode::NOT_FOUND
                            | StatusCode::METHOD_NOT_ALLOWED
                            | StatusCode::NOT_IMPLEMENTED
                    )
                ) =>
            {
                if let Some(i) = polling {
                    self.copies.jobs.remove(i);
                    self.copies.publish(display);
                    (
                        INTERVAL,
                        "This copy is no longer available. Refresh to see recent copies.",
                    )
                } else {
                    self.copies.page = None;
                    (BACKOFF, UNSUPPORTED)
                }
            }
            Err(_) => (
                BACKOFF,
                "Couldn’t update copy status. Check your connection or refresh.",
            ),
        };
        self.copies.due = Instant::now() + delay;
        display.update(move |ui| ui.set_copy_error(error.into()));
    }

    fn update_copy(&mut self, display: &Display, i: usize, job: Job, cancel: bool) -> bool {
        let tracked = &mut self.copies.jobs[i];
        if !cancel && job == tracked.job {
            return false;
        }
        let completed = tracked.update(job, cancel);
        let row = tracked.row();
        let index = self.copies.uncertain.len() + i;
        let active = self.copies.active_count();
        display.update(move |ui| {
            ui.set_active_copies(active);
            ui.get_copy_jobs().set_row_data(index, row);
        });
        completed
    }

    fn copies_finished(&mut self, display: &Display) -> &'static str {
        self.invalidate_search(display);
        // Only the current folder has a cached listing. Never redirect a user
        // browsing Shared, searching, or chatting when a job finishes.
        if self.page == Page::Files && self.listing(display, self.page, self.path.clone()).is_err()
        {
            return "Copy completed. Refresh My files to see the changes.";
        }
        ""
    }

    pub(super) fn start_copy(
        &mut self,
        display: &Display,
        ids: Vec<String>,
        parent: Option<String>,
        copy_index: bool,
    ) -> Result<()> {
        let request = CopyRequest::new(ids, parent, copy_index)?;
        self.submit_copy(display, Submission::new(request))
    }

    fn submit_copy(&mut self, display: &Display, submission: Submission) -> Result<()> {
        let mut message = "";
        match self.api.create_copy(&submission.body) {
            Ok(job) => {
                let completed = job.status == Status::Completed;
                self.copies
                    .jobs
                    .insert(0, Tracked::new(job, Some(submission.body)));
                if completed {
                    message = self.copies_finished(display);
                }
            }
            Err(err) => match Client::status(&err) {
                Some(StatusCode::NOT_FOUND | StatusCode::FORBIDDEN) => bail!(
                    "The source or destination is unavailable, or this server doesn’t support copies. Check access and try again."
                ),
                Some(StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED) => {
                    bail!(UNSUPPORTED)
                }
                Some(StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY) => bail!(
                    "The server rejected the copy options. If it doesn’t support the search index choice, upgrade the server before copying."
                ),
                Some(StatusCode::CONFLICT) => bail!(
                    "The copy request conflicts with an earlier one. Check recent copies before trying again."
                ),
                Some(StatusCode::PAYLOAD_TOO_LARGE) => bail!(
                    "Choose fewer items. A copy can contain up to 4,096 items, 64 levels and 10 GiB."
                ),
                Some(code) if code.is_client_error() && code != StatusCode::REQUEST_TIMEOUT => {
                    bail!("The server rejected this copy. Check the selection and destination.")
                }
                _ => {
                    self.copies.uncertain.insert(0, submission);
                    self.copies.page = Some(0);
                }
            },
        }
        self.copies.due = Instant::now() + INTERVAL;
        self.copies.publish(display);
        display.update(move |ui| {
            ui.set_copy_error(message.into());
            ui.set_panel(Panel::Copies);
        });
        Ok(())
    }

    pub(super) fn copy_action(
        &mut self,
        action: Action,
        id: String,
        display: &Display,
    ) -> Result<()> {
        match action {
            Action::RefreshCopies => {
                self.copies.page = Some(0);
                self.poll_copies(display);
                Ok(())
            }
            Action::RetryCopy => {
                let submission = self.copies.retry(&id)?;
                let result = self.submit_copy(display, submission);
                if result.is_err() {
                    self.copies.publish(display);
                }
                result
            }
            Action::CancelCopy => {
                let Some(i) = self
                    .copies
                    .jobs
                    .iter()
                    .position(|j| j.job.id == id && j.job.active() && !j.canceling)
                else {
                    return Ok(());
                };
                let job = self
                    .api
                    .cancel_copy(&self.copies.jobs[i].job)
                    .map_err(|_| {
                        anyhow::anyhow!(
                            "Cancellation wasn’t confirmed. Refresh to check the result."
                        )
                    })?;
                if self.update_copy(display, i, job, true) {
                    let message = self.copies_finished(display);
                    display.update(move |ui| ui.set_copy_error(message.into()));
                }
                Ok(())
            }
            Action::ShowCopy => self.show_copy(display, &id),
            _ => unreachable!(),
        }
    }

    fn show_copy(&mut self, display: &Display, id: &str) -> Result<()> {
        let roots = &self
            .copies
            .jobs
            .iter()
            .find(|j| j.job.id == id && j.job.status == Status::Completed)
            .context("This copy is no longer listed.")?
            .job
            .root_ids;
        // A copy may have been moved or deleted since publication. Resolve a
        // surviving root, then walk only its owned parents, not the source path.
        let mut destination = None;
        for root in roots {
            match self.api.details(root) {
                Ok(node) if node.owner_id == self.user => {
                    destination = Some(node.parent_id);
                    break;
                }
                Ok(_) => continue,
                Err(err) if Client::status(&err) == Some(StatusCode::NOT_FOUND) => continue,
                Err(_) => bail!("Couldn’t locate the copy. Check your connection and try again."),
            }
        }
        let mut parent = destination.context("The copied items are no longer in My files.")?;
        let mut path = Trail::default();
        while let Some(folder) = parent {
            ensure!(
                !path.0.iter().any(|(id, _)| id == &folder),
                "The destination moved. Try again."
            );
            let node = self
                .api
                .details(&folder)
                .context("Couldn’t open the destination folder")?;
            ensure!(
                node.owner_id == self.user && node.kind == "folder",
                "The destination isn’t in My files."
            );
            parent = node.parent_id;
            path.0.push((node.id, node.name));
        }
        path.0.reverse();
        let ids = roots.clone();
        self.listing(display, Page::Files, path)?;
        display.update(move |ui| {
            if !ui.get_filter().is_empty() {
                ui.set_filter(Default::default());
                ui.invoke_find(Default::default());
            }
            ui.set_panel(Panel::None);
            ui.invoke_mark_ids(model(ids.into_iter().map(Into::into)));
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(id: &str, status: Status) -> Job {
        Job {
            id: id.into(),
            request_id: format!("request-{id}"),
            status,
            completed_items: if status == Status::Completed { 3 } else { 1 },
            total_items: 3,
            root_ids: if status == Status::Completed {
                vec!["root".into()]
            } else {
                vec![]
            },
            error_code: None,
        }
    }

    fn submission() -> Submission {
        Submission::new(
            CopyRequest::new(vec!["b".into(), "a".into()], Some("folder".into()), false).unwrap(),
        )
    }

    #[test]
    fn lost_response_reconciles_by_request_id_without_another_mutation() {
        let mut copies = Copies::default();
        let pending = submission();
        let mut result = job("server", Status::Completed);
        result.request_id = pending.body.request_id.clone();
        copies.uncertain.push(pending);
        assert!(copies.merge(0, vec![result]));
        assert!(copies.uncertain.is_empty());
        assert!(copies.jobs[0].row().completed);
        assert!(copies.jobs[0].request.is_none());
        assert!(copies.retry("server").is_err());
    }

    #[test]
    fn only_a_lost_response_reuses_the_original_key() {
        let mut copies = Copies::default();
        let pending = submission();
        let id = pending.body.request_id.clone();
        let sent = serde_json::to_vec(&pending.body).unwrap();
        copies.uncertain.push(pending);
        let replay = copies.retry(&id).unwrap();
        assert_eq!(serde_json::to_vec(&replay.body).unwrap(), sent);
        assert_eq!(replay.body.request_id, id);
        assert_eq!(replay.body.node_ids, ["b", "a"]);
        assert_eq!(replay.body.parent_id.as_deref(), Some("folder"));
        let mut failed = job("server", Status::Failed);
        failed.request_id = id.clone();
        copies.jobs.push(Tracked::new(failed, Some(replay.body)));
        let restart = copies.retry("server").unwrap();
        assert_ne!(restart.body.request_id, id);
        assert!(!restart.body.copy_index);
        assert_eq!(restart.body.node_ids, ["b", "a"]);
        assert_eq!(restart.body.parent_id.as_deref(), Some("folder"));
        assert!(copies.retry("server").is_err());
    }

    #[test]
    fn completion_wins_a_cancellation_race() {
        let mut tracked = Tracked::new(job("one", Status::Running), Some(submission().body));
        assert!(!tracked.update(job("one", Status::Running), true));
        assert!(tracked.row().active && !tracked.row().cancelable);
        assert!(tracked.update(job("one", Status::Completed), false));
        let row = tracked.row();
        assert!(row.completed && !row.active && !row.retryable);
        assert_eq!(tracked.job.root_ids, ["root"]);
        assert!(!tracked.update(job("one", Status::Completed), true));
        assert!(tracked.row().completed);
    }

    #[test]
    fn recovered_jobs_poll_in_turn_until_terminal_and_redact_unknown_errors() {
        let mut copies = Copies::default();
        copies.merge(
            0,
            vec![
                job("one", Status::Running),
                job("two", Status::Completed),
                job("three", Status::Queued),
            ],
        );
        assert_eq!(copies.next_active(), Some(0));
        assert_eq!(copies.next_active(), Some(2));
        assert_eq!(copies.next_active(), Some(0));
        let mut failed = job("one", Status::Failed);
        failed.error_code = Some("private-name.txt".into());
        copies.merge(
            0,
            vec![
                failed,
                job("two", Status::Completed),
                job("three", Status::Canceled),
            ],
        );
        assert!(copies.next_active().is_none());
        let row = copies.jobs[0].row();
        assert!(row.failed && !row.retryable && !row.detail.contains("private-name"));
        assert!(!copies.jobs[2].row().completed);
    }
}
