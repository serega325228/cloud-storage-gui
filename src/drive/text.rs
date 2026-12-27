use anyhow::{Context, Result, ensure};

use super::Drive;
use crate::{
    Display, Page, Panel, Ui,
    api::{Client, Node},
    presentation::can_preview,
};

pub(crate) fn clear_preview(ui: &Ui<'_>) {
    ui.set_preview_text(Default::default());
    ui.set_preview_truncated(false);
}

pub(super) fn read(api: &mut Client, node: &Node) -> Result<(String, bool)> {
    ensure!(
        node.complete,
        "Finish the upload before previewing this file."
    );
    ensure!(
        can_preview(node),
        "Preview unsupported. Choose a completed text file."
    );
    api.preview(node)
}

pub(super) fn current_list(ui: &Ui<'_>, revision: i32, id: &str) -> bool {
    ui.get_panel() == Panel::None
        && matches!(ui.get_page(), Page::Files | Page::Shared)
        && ui.get_revision() == revision
        && ui.get_marked_count() == 1
        && ui.invoke_marked(id.into(), revision)
}

pub(super) fn show(ui: &Ui<'_>, (text, truncated): (String, bool)) {
    ui.set_preview_text(text.into());
    ui.set_preview_truncated(truncated);
    ui.set_panel(Panel::Preview);
}

impl Drive {
    pub(super) fn preview(&mut self, display: &Display) -> Result<()> {
        let node = self.selected.as_ref().context("Select a file first.")?;
        let content = read(&mut self.api, node)?;
        let id = node.id.clone();
        display.update(move |ui| {
            if ui.get_panel() == Panel::Info && ui.get_selected().id == id.as_str() {
                show(&ui, content);
            }
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_preview_still_checks_upload_state_and_format() {
        let mut api = Client::new("http://127.0.0.1").unwrap();
        let mut node: Node = serde_json::from_value(serde_json::json!({
            "id": "shared", "name": "記録.txt", "owner_id": "other", "kind": "file",
            "size": 0, "complete": true, "created_at": "", "index_status": ""
        }))
        .unwrap();
        assert_eq!(read(&mut api, &node).unwrap(), (String::new(), false));
        node.name = "記録.bin".into();
        let reason = read(&mut api, &node).unwrap_err();
        assert!(reason.to_string().contains("unsupported"));
        node.complete = false;
        let reason = read(&mut api, &node).unwrap_err();
        assert!(reason.to_string().contains("upload"));
    }
}
