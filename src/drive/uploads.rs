use std::{collections::VecDeque, sync::atomic::Ordering};

use anyhow::{Context, Result, ensure};

use super::{Client, Display, Drive, Page, Panel, Source, Transfer, model, size};

pub(super) struct Uploads {
    parent: Option<String>,
    pending: VecDeque<(Source, bool)>,
    index: Option<bool>,
    completed: usize,
    failures: Vec<String>,
}

impl Uploads {
    fn summary(&self) -> String {
        let mut message = format!(
            "{} uploaded, {} failed, {} not attempted.",
            self.completed,
            self.failures.len(),
            self.pending.len()
        );
        if let Some(first) = self.failures.first() {
            message.push(' ');
            message.push_str(first);
        }
        message
    }
}

impl Drive {
    fn upload_target(&mut self, parent: Option<&str>) -> Result<String> {
        ensure!(self.page == Page::Files, "Upload to My files only.");
        let Some(id) = parent else {
            return Ok("My files".into());
        };
        let target = self.api.details(id)?;
        ensure!(
            target.kind == "folder" && target.owner_id == self.user,
            "This upload destination is unavailable."
        );
        Ok(target.name)
    }

    pub(crate) fn review_uploads(
        &mut self,
        display: &Display,
        parent: Option<String>,
        sources: Vec<Source>,
        rejected: Vec<String>,
    ) -> Result<()> {
        let destination = self.upload_target(parent.as_deref())?;
        let mut pending = VecDeque::with_capacity(sources.len());
        let mut items = Vec::with_capacity(sources.len());
        let mut eligible = 0;
        for source in sources {
            let method = if (1..=32 * 1024 * 1024).contains(&source.size) {
                self.api.index_method(&source.name)?
            } else {
                None
            };
            let label = match method.as_deref() {
                Some("ocr") => " · Image OCR",
                Some(_) => " · Text",
                None => "",
            };
            items.push(format!("{} · {}{label}", source.name, size(source.size)));
            eligible += i32::from(method.is_some());
            pending.push_back((source, method.is_some()));
        }
        self.uploads = Some(Uploads {
            parent,
            pending,
            index: None,
            completed: 0,
            failures: vec![],
        });
        display.update(move |ui| {
            ui.set_upload_destination(destination.into());
            ui.set_upload_items(model(items.into_iter().map(Into::into)));
            ui.set_upload_rejected(model(rejected.into_iter().map(Into::into)));
            ui.set_upload_eligible(eligible);
            ui.set_panel(Panel::Upload);
        });
        Ok(())
    }

    pub(super) fn start_uploads(&mut self, display: &Display, index: bool) -> Result<()> {
        let batch = self.uploads.as_mut().context("Choose files to upload.")?;
        ensure!(
            batch.index.is_none() && !batch.pending.is_empty(),
            "Choose files to upload."
        );
        batch.index = Some(index);
        self.continue_uploads(display)
    }

    pub(super) fn continue_uploads(&mut self, display: &Display) -> Result<()> {
        let mut batch = self.uploads.take().context("Choose files to upload.")?;
        let index = batch.index.context("Confirm the upload first.")?;
        if let Err(error) = self.upload_target(batch.parent.as_deref()) {
            self.transfer = None;
            display.update(|ui| ui.set_panel(Panel::None));
            return Err(error.context(batch.summary()));
        }
        loop {
            if let Some(transfer) = self.transfer.as_mut() {
                match transfer.run(&mut self.api, display) {
                    Ok(true) => {
                        self.transfer = None;
                        batch.completed += 1;
                        self.invalidate_search(display);
                    }
                    outcome => {
                        // Retain the existing node, not a second create request, for Resume.
                        self.uploads = Some(batch);
                        return outcome.map(|_| ());
                    }
                }
            }
            if batch.pending.is_empty() {
                break;
            }
            if display.paused.load(Ordering::Relaxed) {
                self.uploads = Some(batch);
                return Ok(());
            }
            let (source, eligible) = batch.pending.pop_front().unwrap();
            if let Err(error) = source.recheck() {
                batch.failures.push(format!("{}: {error}", source.name));
                continue;
            }
            match self.api.create_file(
                batch.parent.as_deref(),
                &source.name,
                source.size,
                index && eligible,
            ) {
                Ok(node) => self.transfer = Some(Transfer::Upload(node, source)),
                Err(error) => {
                    let conflict = Client::status(&error) == Some(reqwest::StatusCode::CONFLICT);
                    batch.failures.push(format!("{}: {error}", source.name));
                    // A missing receipt is ambiguous. Refresh instead of replaying this POST.
                    if !conflict {
                        break;
                    }
                }
            }
        }
        self.finish_uploads(display, batch)
    }

    pub(super) fn stop_uploads(&mut self, display: &Display) -> Result<()> {
        let mut batch = self.uploads.take().unwrap();
        if batch.index.is_none() {
            display.update(|ui| ui.set_panel(Panel::None));
            return Ok(());
        }
        if let Some(Transfer::Upload(node, _)) = self.transfer.take() {
            batch.failures.push(format!(
                "{}: stopped. Resume the incomplete file from Details.",
                node.name
            ));
        }
        self.finish_uploads(display, batch)
    }

    fn finish_uploads(&mut self, display: &Display, batch: Uploads) -> Result<()> {
        let failed = !batch.failures.is_empty();
        let message = if !failed && batch.pending.is_empty() {
            if batch.completed == 1 {
                "File uploaded.".to_owned()
            } else {
                format!("{} files uploaded.", batch.completed)
            }
        } else {
            batch.summary()
        };
        display.update(move |ui| {
            ui.set_panel(Panel::None);
            ui.set_error(failed);
            ui.set_notice(message.into());
        });
        self.refresh(display)
            .context("Check the destination. The file list could not be refreshed.")
    }
}
