//! The UI owns the native gesture, the worker owns the export and the only
//! authenticated connection. No account data crosses the Shell boundary.
use crate::{
    App, Display, Panel, Request, Ui,
    drive::Drive,
    export::{Export, Staged},
    ole, selection,
};
use anyhow::{Context, Result, anyhow, ensure};
use slint::{ComponentHandle, Timer};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};

pub(crate) enum Command {
    Begin(Box<Export>),
    Fetch(Option<usize>, mpsc::SyncSender<Result<Arc<Staged>>>),
    Finish(bool),
    Decide(bool),
}

// Explorer can release or cancel a data object while a delayed GetData call
// is still starting. Order enqueue with Finish, not with the network reply:
// a retained reader must never fetch from the next drag (or next account).
struct Delivery(Mutex<Option<mpsc::Sender<Request>>>);

impl Delivery {
    fn request(&self, index: Option<usize>) -> Result<mpsc::Receiver<Result<Arc<Staged>>>> {
        let (reply, rx) = mpsc::sync_channel(1);
        let sender = self.0.lock().unwrap();
        let tx = sender.as_ref().context("Export ended.")?;
        ensure!(
            tx.send(Request::Explorer(Command::Fetch(index, reply)))
                .is_ok(),
            "Export stopped."
        );
        Ok(rx)
    }

    fn finish(&self, success: bool) {
        if let Some(tx) = self.0.lock().unwrap().take() {
            let _ = tx.send(Request::Explorer(Command::Finish(success)));
        }
    }
}

#[derive(Default)]
pub(crate) enum Drag {
    #[default]
    Idle,
    Active(Box<Export>),
    Confirm(Box<Export>),
}

impl Drag {
    pub(crate) fn running(&self) -> bool {
        matches!(self, Self::Active(_))
    }

    pub(crate) fn handle(
        &mut self,
        command: Command,
        drive: Option<&mut Drive>,
        display: &Display,
    ) -> Result<()> {
        match command {
            Command::Begin(export) => *self = Self::Active(export),
            Command::Fetch(index, reply) => {
                let result = match (self, drive) {
                    (Self::Active(export), Some(active)) => {
                        active.export_fetch(export, index, display)
                    }
                    _ => Err(anyhow!("Export session ended.")),
                };
                if let Err(error) = &result {
                    let message = format!("{error:#}");
                    display.update(move |ui| {
                        ui.set_error(true);
                        ui.set_notice(message.into());
                    });
                }
                let _ = reply.send(result);
            }
            Command::Finish(success) => {
                let Self::Active(export) = std::mem::take(self) else {
                    return Ok(());
                };
                if success
                    && drive.is_some()
                    && !display.paused.load(Ordering::Relaxed)
                    && export.removable()
                {
                    *self = Self::Confirm(export);
                    display.update(|ui| {
                        ui.set_notice(Default::default());
                        ui.set_panel(Panel::Exported);
                    });
                } else if drive.is_some() {
                    display.update(|ui| {
                        if !ui.get_error() {
                            ui.set_notice(
                                "Cloud originals kept. Check the destination in Explorer.".into(),
                            );
                        }
                    });
                }
            }
            Command::Decide(remove) => {
                let Self::Confirm(mut export) = std::mem::take(self) else {
                    return Ok(());
                };
                display.update(|ui| ui.set_panel(Panel::None));
                if remove {
                    let Some(destination) = rfd::FileDialog::new()
                        .set_title("Select the Explorer destination containing the copies")
                        .pick_folder()
                    else {
                        display.message("Cloud originals kept.");
                        return Ok(());
                    };
                    display.message("Comparing the local copies with the exported items…");
                    export.verify_destination(&destination)?;
                    drive
                        .context("Sign in again.")?
                        .remove_export(&mut export, display)?;
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn bind(window: &App, tx: mpsc::Sender<Request>, paused: Arc<AtomicBool>) {
    let ui = window.global::<Ui>();
    ui.set_windows(true);
    let decisions = tx.clone();
    let weak = window.as_weak();
    ui.on_export_decision(move |remove| {
        let app = weak.unwrap();
        let ui = app.global::<Ui>();
        if ui.get_panel() == Panel::Exported && !ui.get_busy() {
            ui.set_busy(
                decisions
                    .send(Request::Explorer(Command::Decide(remove)))
                    .is_ok(),
            );
        }
    });
    let weak = window.as_weak();
    ui.on_export_item(move |id, revision, icon, tint| {
        // Leave the Slint pointer callback before OLE enters a nested event loop.
        let weak = weak.clone();
        let tx = tx.clone();
        let paused = paused.clone();
        Timer::single_shot(Duration::ZERO, move || {
            let Some(app) = weak.upgrade() else { return };
            let ui = app.global::<Ui>();
            if ui.get_busy()
                || ui.get_dragging()
                || ui.get_sweeping()
                || ui.get_panel() != Panel::None
                || revision != ui.get_revision()
                || unsafe { GetAsyncKeyState(VK_LBUTTON.0.into()) } >= 0
            {
                return;
            }
            let items = selection::export_items(&ui, id, revision);
            if items.is_empty() {
                return;
            }
            if items
                .iter()
                .any(|e| !e.complete || (!e.folder && e.byte_size.parse::<u64>().is_err()))
            {
                ui.set_error(true);
                ui.set_notice(
                    "Finish uploading all selected files before dragging to Explorer.".into(),
                );
                return;
            }
            let folders = items.iter().any(|item| item.folder);
            let names = items
                .iter()
                .map(|item| {
                    (
                        item.name.to_string(),
                        item.byte_size.parse().unwrap_or_default(),
                    )
                })
                .collect();
            let export = Export::new(ui.get_user_id().into(), items);
            paused.store(false, Ordering::Relaxed);
            if tx
                .send(Request::Explorer(Command::Begin(Box::new(export))))
                .is_err()
            {
                return;
            }
            ui.set_busy(true);
            ui.set_exporting(true);
            ui.set_error(false);
            ui.set_notice(Default::default());
            let delivery = Arc::new(Delivery(Mutex::new(Some(tx))));
            let finish = delivery.clone();
            let result = ole::start(
                names,
                folders,
                &icon,
                tint.color(),
                app.window().scale_factor(),
                move |index| delivery.request(index)?.recv().context("Export stopped.")?,
                move |success| finish.finish(success),
            );
            if let Err(error) = result {
                ui.set_error(true);
                ui.set_notice(error.to_string().into());
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_reader_cannot_request_the_next_exports_contents() {
        let (tx, rx) = mpsc::channel();
        let old = Delivery(Mutex::new(Some(tx.clone())));
        let pending = old.request(Some(0)).unwrap();
        old.finish(false);
        let new = Delivery(Mutex::new(Some(tx)));
        assert!(old.request(None).is_err());
        let next = new.request(Some(1)).unwrap();
        let Request::Explorer(Command::Fetch(Some(0), reply)) = rx.try_recv().unwrap() else {
            panic!("missing original read");
        };
        assert!(matches!(
            rx.try_recv(),
            Ok(Request::Explorer(Command::Finish(false)))
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(Request::Explorer(Command::Fetch(Some(1), _)))
        ));
        drop(reply);
        assert!(pending.recv().is_err());
        assert!(next.recv().is_err());
    }
}
