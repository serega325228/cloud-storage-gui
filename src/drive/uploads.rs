use std::{
    collections::{HashMap, VecDeque},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, Result, ensure};

use super::{Client, Display, Drive, Page, Panel, Transfer, model, size};
use crate::transfer::{Local, Tree, TreeEntry};

struct Pending {
    entry: TreeEntry,
    eligible: bool,
}

pub(super) struct Uploads {
    parent: Option<String>,
    pending: VecDeque<Pending>,
    // Indexed by preorder position, never by name. A missing ID skips the entire subtree.
    folders: Vec<Option<String>>,
    index: Option<bool>,
    completed: usize,
    failed: usize,
    first_failure: Option<String>,
    uncertain: usize,
}

impl Uploads {
    fn new(parent: Option<String>, pending: VecDeque<Pending>) -> Self {
        Self {
            parent,
            folders: vec![None; pending.len()],
            pending,
            index: None,
            completed: 0,
            failed: 0,
            first_failure: None,
            uncertain: 0,
        }
    }

    fn next(&mut self, pause: &AtomicBool) -> Option<(usize, Pending)> {
        while !pause.load(Ordering::Relaxed) {
            let item = self.pending.pop_front()?;
            if item.entry.parent.is_none_or(|i| self.folders[i].is_some()) {
                return Some((self.folders.len() - self.pending.len() - 1, item));
            }
        }
        None
    }

    fn fail(&mut self, message: impl FnOnce() -> String) {
        self.failed += 1;
        self.first_failure.get_or_insert_with(message);
    }

    fn summary(&self) -> String {
        let remaining = self.folders.len() - self.completed - self.failed - self.uncertain;
        let mut message = format!(
            "{} uploaded, {} failed, {remaining} not attempted.",
            self.completed, self.failed
        );
        if self.uncertain != 0 {
            message
                .push_str(" One creation is unconfirmed. Check the destination before retrying.");
        }
        if let Some(first) = &self.first_failure {
            message.push(' ');
            message.push_str(first);
        }
        message
    }
}

// The sheet lays out every child. Bound its cost independently of the tree size.
fn preview(rows: &mut Vec<String>, total: usize) {
    if rows.len() < total {
        rows.push(format!("… and {} more", total - rows.len()));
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
            target.id == id && target.kind == "folder" && target.owner_id == self.user,
            "This upload destination is unavailable."
        );
        Ok(target.name)
    }

    pub(crate) fn review_uploads(
        &mut self,
        display: &Display,
        parent: Option<String>,
        tree: Tree,
    ) -> Result<()> {
        let destination = self.upload_target(parent.as_deref())?;
        let mut pending = VecDeque::with_capacity(tree.entries.len());
        let mut items = Vec::new();
        let mut eligible = 0;
        let mut files = 0;
        let mut bytes = 0u64;
        let mut methods = HashMap::new();
        for entry in tree.entries {
            ensure!(
                !display.paused.load(Ordering::Relaxed),
                "Upload review canceled."
            );
            let mut method = None;
            if let Local::File(source) = &entry.local {
                files += 1;
                bytes = bytes
                    .checked_add(source.size)
                    .context("Upload size exceeds the supported total.")?;
                if (1..=32 * 1024 * 1024).contains(&source.size) {
                    // The server selects extraction by filename extension.
                    let extension = Path::new(&source.name)
                        .extension()
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    let suggestion = match methods.entry(extension) {
                        std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                        std::collections::hash_map::Entry::Vacant(e) => {
                            e.insert(self.api.index_method(&source.name)?)
                        }
                    };
                    method = suggestion.as_deref();
                }
            }
            if items.len() < 12 {
                let mut names = vec![entry.local.name()];
                let mut ancestor = entry.parent;
                while let Some(i) = ancestor {
                    let parent: &Pending = &pending[i];
                    names.push(parent.entry.local.name());
                    ancestor = parent.entry.parent;
                }
                names.reverse();
                let mut line = names.join("/");
                match &entry.local {
                    Local::Folder { .. } => line.push('/'),
                    Local::File(source) => {
                        line.push_str(" · ");
                        line.push_str(&size(source.size));
                        line.push_str(match method {
                            Some("ocr") => " · Image OCR",
                            Some(_) => " · Text",
                            None => "",
                        });
                    }
                }
                items.push(line);
            }
            eligible += i32::from(method.is_some());
            pending.push_back(Pending {
                entry,
                eligible: method.is_some(),
            });
        }
        ensure!(
            !display.paused.load(Ordering::Relaxed),
            "Upload review canceled."
        );
        let folders = pending.len() - files;
        let summary = format!(
            "{folders} folder{} · {files} file{} · {}",
            if folders == 1 { "" } else { "s" },
            if files == 1 { "" } else { "s" },
            size(bytes)
        );
        preview(&mut items, pending.len());
        let mut rejected = tree.rejected;
        let count = rejected.len();
        rejected.truncate(12);
        preview(&mut rejected, count);
        self.uploads = Some(Uploads::new(parent, pending));
        display.update(move |ui| {
            ui.set_upload_destination(destination.into());
            ui.set_upload_summary(summary.into());
            ui.set_upload_files(files as i32);
            ui.set_upload_items(model(items.into_iter().map(Into::into)));
            ui.set_upload_rejected(model(rejected.into_iter().map(Into::into)));
            ui.set_upload_eligible(eligible);
            ui.set_panel(Panel::Upload);
        });
        Ok(())
    }

    pub(super) fn start_uploads(&mut self, display: &Display, index: bool) -> Result<()> {
        let batch = self.uploads.as_mut().context("Choose items to upload.")?;
        ensure!(
            batch.index.is_none() && !batch.pending.is_empty(),
            "Choose items to upload."
        );
        batch.index = Some(index);
        display.update(|ui| {
            ui.set_panel(Panel::Transfer);
            ui.set_transfer_title("Checking destination…".into());
            ui.set_progress(0.0);
            ui.set_progress_label(Default::default());
        });
        self.continue_uploads(display)
    }

    pub(super) fn continue_uploads(&mut self, display: &Display) -> Result<()> {
        let mut batch = self.uploads.take().context("Choose items to upload.")?;
        let index = batch.index.context("Confirm the upload first.")?;
        if let Err(error) = self.upload_target(batch.parent.as_deref()) {
            self.uploads = Some(batch);
            return Err(error);
        }
        self.invalidate_search(display);
        loop {
            if let Some(transfer) = self.transfer.as_mut() {
                match transfer.run(&mut self.api, display) {
                    Ok(true) => {
                        self.transfer = None;
                        batch.completed += 1;
                    }
                    outcome => {
                        // Retain the existing node, not a second create request, for Resume.
                        self.uploads = Some(batch);
                        let refresh = self.refresh(display);
                        return outcome.and(refresh);
                    }
                }
            }
            let Some((position, Pending { entry, eligible })) = batch.next(&display.paused) else {
                if batch.pending.is_empty() {
                    break;
                }
                self.uploads = Some(batch);
                return self.refresh(display);
            };
            let total = batch.folders.len();
            let name = entry.local.name();
            let title = format!("Creating {name}");
            display.update(move |ui| {
                ui.set_upload_progress(format!("Item {} of {total}", position + 1).into());
                ui.set_transfer_title(title.into());
                ui.set_progress(position as f32 / total as f32);
                ui.set_progress_label(Default::default());
            });
            if let Err(error) = entry.local.recheck() {
                batch.fail(|| format!("{name}: {error}"));
                continue;
            }
            let parent = match entry.parent {
                None => batch.parent.as_deref(),
                Some(i) => batch.folders[i].as_deref(),
            };
            let (kind, expected_size, result) = match &entry.local {
                Local::Folder { .. } => ("folder", None, self.api.folder(parent, name)),
                Local::File(source) => (
                    "file",
                    Some(source.size),
                    self.api
                        .create_file(parent, name, source.size, index && eligible),
                ),
            };
            match result {
                Ok(node)
                    if !node.id.is_empty()
                        && node.owner_id == self.user
                        && node.parent_id.as_deref() == parent
                        && node.kind == kind
                        && node.size == expected_size
                        && node.name == name =>
                {
                    match entry.local {
                        Local::Folder { .. } => {
                            batch.folders[position] = Some(node.id);
                            batch.completed += 1;
                        }
                        Local::File(source) => self.transfer = Some(Transfer::Upload(node, source)),
                    }
                }
                Err(error) if Client::status(&error) == Some(reqwest::StatusCode::CONFLICT) => {
                    batch.fail(|| {
                        format!("{name}: Name already in use. Skipped this item and its contents.")
                    });
                }
                Err(error) if Client::status(&error).is_some_and(|s| s.is_client_error()) => {
                    batch.fail(|| format!("{name}: {error}"));
                    break;
                }
                _ => {
                    // A matching name is not proof of ownership of a lost receipt. Never
                    // adopt that directory, merge children, or replay the create request.
                    batch.uncertain += 1;
                    if self.api.signed_in()
                        && let Ok(nodes) = self.api.list(parent)
                    {
                        let found = nodes
                            .iter()
                            .any(|node| node.owner_id == self.user && node.name == name);
                        batch.first_failure.get_or_insert_with(|| {
                            if found {
                                format!("{name} already appears in the destination.")
                            } else {
                                format!("{name} is not visible yet.")
                            }
                        });
                    }
                    break;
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
            batch.fail(|| {
                format!(
                    "{}: stopped. Check Details to resume an incomplete file.",
                    node.name
                )
            });
        }
        self.finish_uploads(display, batch)
    }

    fn finish_uploads(&mut self, display: &Display, batch: Uploads) -> Result<()> {
        let failed = batch.failed > 0 || batch.uncertain > 0;
        let mut message = if batch.completed == batch.folders.len() {
            match batch.completed {
                1 if batch.folders[0].is_none() => "File uploaded.".to_owned(),
                1 => "Folder uploaded.".to_owned(),
                n => format!("{n} items uploaded."),
            }
        } else {
            batch.summary()
        };
        let refresh_failed = self.refresh(display).is_err();
        if refresh_failed {
            message.push_str(" Refresh failed. Check the destination.");
        }
        display.update(move |ui| {
            ui.set_panel(Panel::None);
            ui.set_upload_progress(Default::default());
            ui.set_error(failed || refresh_failed);
            ui.set_notice(message.into());
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_skips_descendants_without_reparenting_siblings() {
        let pending = [None, Some(0), Some(1), Some(2), Some(0), None]
            .into_iter()
            .map(|parent| Pending {
                entry: TreeEntry {
                    parent,
                    local: Local::Folder {
                        path: "data".into(),
                        id: (0, 0),
                    },
                },
                eligible: false,
            })
            .collect();
        let mut batch = Uploads::new(None, pending);
        let pause = AtomicBool::new(false);
        let (root, _) = batch.next(&pause).unwrap();
        batch.folders[root] = Some("created".into());
        batch.completed += 1;
        assert_eq!(batch.next(&pause).unwrap().0, 1);
        batch.fail(|| "Name conflict.".into());
        pause.store(true, Ordering::Relaxed);
        assert!(batch.next(&pause).is_none());
        pause.store(false, Ordering::Relaxed);
        let (sibling, pending) = batch.next(&pause).unwrap();
        assert_eq!(sibling, 4);
        assert_eq!(
            batch.folders[pending.entry.parent.unwrap()].as_deref(),
            Some("created")
        );
        batch.completed += 1;
        assert_eq!(batch.next(&pause).unwrap().0, 5);
        batch.completed += 1;
        assert_eq!(
            batch.summary(),
            "3 uploaded, 1 failed, 2 not attempted. Name conflict."
        );
    }
}
