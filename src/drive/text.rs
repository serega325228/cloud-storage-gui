use anyhow::{Context, Result, ensure};

use super::Drive;
use crate::{Display, Panel, Ui, presentation::can_preview};

pub(crate) fn clear_preview(ui: &Ui<'_>) {
    ui.set_preview_text(Default::default());
    ui.set_preview_truncated(false);
}

impl Drive {
    pub(super) fn preview(&mut self, display: &Display) -> Result<()> {
        let node = self.selected.as_ref().context("Select a file first.")?;
        ensure!(
            can_preview(node),
            "Preview unsupported. Choose a completed text file."
        );
        let (text, truncated) = self.api.preview(node)?;
        let id = node.id.clone();
        display.update(move |ui| {
            if ui.get_panel() == Panel::Info && ui.get_selected().id == id.as_str() {
                ui.set_preview_text(text.into());
                ui.set_preview_truncated(truncated);
                ui.set_panel(Panel::Preview);
            }
        });
        Ok(())
    }
}
