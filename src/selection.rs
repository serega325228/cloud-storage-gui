use std::{cell::RefCell, collections::HashSet, rc::Rc};

use slint::{ComponentHandle, DataTransfer, Model, ModelExt, ModelRc, SharedString};

use crate::{Action, App, Batch, Entry, Page, Panel, Request, Ui};

#[derive(Default)]
struct Selection {
    ids: HashSet<SharedString>,
    anchor: Option<SharedString>,
    sweep: Option<Sweep>,
}

struct Sweep {
    start: SharedString,
    additive: bool,
    saved: Option<HashSet<SharedString>>,
    end: Option<SharedString>,
}

fn range_indices(
    rows: &ModelRc<Entry>,
    start: &SharedString,
    end: &SharedString,
) -> Option<std::ops::RangeInclusive<usize>> {
    let a = rows.iter().position(|row| row.id == *start)?;
    let b = rows.iter().position(|row| row.id == *end)?;
    Some(a.min(b)..=a.max(b))
}

impl Selection {
    fn begin(&mut self, start: SharedString, additive: bool) {
        self.finish(false);
        self.sweep = Some(Sweep {
            start,
            additive,
            saved: None,
            end: None,
        });
    }

    fn extend(&mut self, rows: &ModelRc<Entry>, end: SharedString) -> bool {
        let Some(sweep) = &mut self.sweep else {
            return false;
        };
        if sweep.end.as_ref() == Some(&end) {
            return false;
        }
        let Some(range) = range_indices(rows, &sweep.start, &end) else {
            return false;
        };
        // Leave the previous Shift anchor intact until release.
        let saved = sweep
            .saved
            .get_or_insert_with(|| std::mem::take(&mut self.ids));
        if sweep.additive {
            self.ids.clone_from(saved);
        } else {
            self.ids.clear();
        }
        self.ids
            .extend(range.filter_map(|i| rows.row_data(i).map(|row| row.id)));
        sweep.end = Some(end);
        true
    }

    fn finish(&mut self, commit: bool) -> bool {
        if let Some(sweep) = self.sweep.take()
            && let Some(saved) = sweep.saved
        {
            if commit {
                self.anchor = Some(sweep.start);
            } else {
                self.ids = saved;
                return true;
            }
        }
        false
    }

    // Only unmodified desktop body clicks reach here. The first click sets
    // both the single selection and the stable ID for a native double-click.
    fn file_click(&mut self, id: SharedString, double: bool) -> bool {
        if double && self.anchor.as_ref() == Some(&id) && self.ids.len() == 1 {
            return true;
        }
        self.ids.clear();
        self.ids.insert(id.clone());
        self.anchor = Some(id);
        false
    }

    fn click(
        &mut self,
        rows: &ModelRc<Entry>,
        id: SharedString,
        toggle: bool,
        range: bool,
    ) -> bool {
        if range
            && let Some(anchor) = &self.anchor
            && let Some(indices) = range_indices(rows, anchor, &id)
        {
            if !toggle {
                self.ids.clear();
            }
            self.ids
                .extend(indices.filter_map(|i| rows.row_data(i).map(|row| row.id)));
            return true;
        }
        if !toggle && !range && self.ids.is_empty() {
            return false;
        }
        self.anchor = Some(id.clone());
        if !self.ids.remove(&id) {
            self.ids.insert(id);
        }
        true
    }

    fn reconcile(&mut self, rows: &ModelRc<Entry>) -> (bool, bool, bool) {
        let mut owned = true;
        let mut shared = true;
        let mut complete = true;
        let mut present = HashSet::with_capacity(self.ids.len());
        if !self.ids.is_empty() {
            for row in rows.iter().filter(|row| self.ids.contains(&row.id)) {
                owned &= row.owned;
                shared &= !row.owned;
                complete &= row.complete;
                present.insert(row.id);
            }
        }
        self.ids = present;
        if self.sweep.is_none() {
            self.anchor = self.anchor.take().filter(|id| self.ids.contains(id));
        }
        let can_delete = owned && !self.ids.is_empty();
        (
            can_delete && complete,
            shared && complete && (1..=100).contains(&self.ids.len()),
            can_delete,
        )
    }

    fn publish(&mut self, ui: &Ui<'_>) {
        let (can_move, can_copy, can_delete) = self.reconcile(&ui.get_visible_entries());
        ui.set_can_delete(can_delete);
        ui.set_can_move(can_move);
        ui.set_can_copy(can_copy);
        ui.set_marked_count(self.ids.len() as i32);
        ui.set_revision(ui.get_revision().wrapping_add(1));
    }

    fn snapshot(&self, rows: &ModelRc<Entry>) -> Vec<String> {
        rows.iter()
            .filter(|row| self.ids.contains(&row.id))
            .map(|row| row.id.into())
            .collect()
    }

    fn delete_items(&self, rows: &ModelRc<Entry>) -> Option<(ModelRc<Entry>, bool)> {
        let mut folders = false;
        let items = crate::presentation::model(
            rows.iter()
                .filter(|row| row.owned && self.ids.contains(&row.id))
                .inspect(|row| folders |= row.folder),
        );
        (items.row_count() > 0 && items.row_count() == self.ids.len()).then_some((items, folders))
    }
}

#[cfg(windows)]
pub(crate) fn export_items(ui: &Ui<'_>, id: SharedString, revision: i32) -> Vec<Entry> {
    let rows = ui.get_visible_entries();
    if ui.invoke_marked(id.clone(), revision) {
        rows.iter()
            .filter(|row| ui.invoke_marked(row.id.clone(), revision))
            .collect()
    } else {
        rows.iter().find(|row| row.id == id).into_iter().collect()
    }
}

// Slint keeps user_data process-local. Never parse native MIME data or file paths.
struct Drag {
    source: SharedString,
    revision: i32,
}

fn payload(source: SharedString, revision: i32) -> DataTransfer {
    let mut data = DataTransfer::default();
    data.set_user_data(Rc::new(Drag { source, revision }));
    data
}

fn resolve(data: &DataTransfer, revision: i32) -> Option<Rc<Drag>> {
    data.user_data()?
        .downcast::<Drag>()
        .ok()
        .filter(|drag| drag.revision == revision)
}

pub(super) fn bind(window: &App, send: impl Fn(Request) + 'static) {
    let ui = window.global::<Ui>();
    let selection = Rc::new(RefCell::new(Selection::default()));
    let state = selection.clone();
    ui.on_marked(move |id, _| state.borrow().ids.contains(&id));
    let state = selection.clone();
    let weak = window.as_weak();
    ui.on_find(move |filter| {
        let app = weak.unwrap();
        let ui = app.global::<Ui>();
        let rows = ui.get_entries();
        let term = filter.trim().to_lowercase();
        ui.set_visible_entries(if term.is_empty() {
            rows
        } else {
            ModelRc::new(rows.filter(move |row| row.name.to_lowercase().contains(&term)))
        });
        let mut state = state.borrow_mut();
        state.finish(false);
        ui.set_sweeping(false);
        state.publish(&ui);
    });
    let weak = window.as_weak();
    let state = selection.clone();
    ui.on_begin_sweep(move |id, additive| {
        let app = weak.unwrap();
        let ui = app.global::<Ui>();
        if !ui.get_busy() && !ui.get_dragging() && ui.get_panel() == Panel::None {
            state.borrow_mut().begin(id, additive);
            ui.set_sweeping(true);
        }
    });
    let weak = window.as_weak();
    let state = selection.clone();
    ui.on_extend_sweep(move |end| {
        let app = weak.unwrap();
        let ui = app.global::<Ui>();
        let mut state = state.borrow_mut();
        if state.extend(&ui.get_visible_entries(), end) {
            state.publish(&ui);
        }
    });
    let weak = window.as_weak();
    let state = selection.clone();
    ui.on_end_sweep(move |commit| {
        let app = weak.unwrap();
        let ui = app.global::<Ui>();
        let mut state = state.borrow_mut();
        if state.finish(commit) {
            state.publish(&ui);
        }
        ui.set_sweeping(false);
    });
    let weak = window.as_weak();
    let state = selection.clone();
    ui.on_file_clicked(move |id, double| {
        let app = weak.unwrap();
        let ui = app.global::<Ui>();
        let mut state = state.borrow_mut();
        if state.file_click(id.clone(), double) {
            ui.invoke_preview_file(id, ui.get_revision());
        } else {
            state.publish(&ui);
        }
    });
    let weak = window.as_weak();
    let state = selection.clone();
    ui.on_row_pressed(move |id, toggle, range| {
        let app = weak.unwrap();
        let ui = app.global::<Ui>();
        if ui.get_busy() || ui.get_sweeping() {
            return;
        }
        let mut state = state.borrow_mut();
        if state.click(&ui.get_visible_entries(), id.clone(), toggle, range) {
            state.publish(&ui);
        } else {
            ui.invoke_perform(Action::Open, id);
        }
    });
    let weak = window.as_weak();
    let state = selection.clone();
    ui.on_mark_ids(move |ids| {
        let app = weak.unwrap();
        let mut state = state.borrow_mut();
        state.sweep = None;
        app.global::<Ui>().set_sweeping(false);
        state.ids = ids.iter().collect();
        state.anchor = ids.row_data(0);
        state.publish(&app.global::<Ui>());
    });
    let weak = window.as_weak();
    let state = selection.clone();
    ui.on_mark_all(move || {
        let app = weak.unwrap();
        let ui = app.global::<Ui>();
        let mut state = state.borrow_mut();
        state.sweep = None;
        ui.set_sweeping(false);
        state.ids = ui.get_visible_entries().iter().map(|row| row.id).collect();
        state.anchor = ui.get_visible_entries().row_data(0).map(|row| row.id);
        state.publish(&ui);
    });
    let weak = window.as_weak();
    let state = selection.clone();
    ui.on_request_delete(move || {
        let app = weak.unwrap();
        let ui = app.global::<Ui>();
        if ui.get_busy()
            || ui.get_sweeping()
            || ui.get_dragging()
            || ui.get_page() != Page::Files
            || !ui.get_can_delete()
            || ui.get_deletion_needs_refresh()
            || !matches!(ui.get_panel(), Panel::None | Panel::Info)
        {
            return;
        }
        // Freeze the exact rows shown in the confirmation. A copy finishing
        // in the background can refresh the listing while the sheet is open.
        if let Some((items, folders)) = state.borrow().delete_items(&ui.get_visible_entries()) {
            ui.set_delete_items(items);
            ui.set_delete_folders(folders);
            ui.invoke_show(Panel::RemoveSelection);
        }
    });
    let weak = window.as_weak();
    let state = selection.clone();
    let send = Rc::new(send);
    let submit = send.clone();
    ui.on_batch(move |operation| {
        let app = weak.unwrap();
        let ui = app.global::<Ui>();
        if operation == Batch::Remove {
            if ui.get_panel() == Panel::RemoveSelection
                && ui.get_page() == Page::Files
                && !ui.get_deletion_needs_refresh()
            {
                let roots = ui
                    .get_delete_items()
                    .iter()
                    .map(|item| crate::drive::DeleteRoot {
                        id: item.id.into(),
                        folder: item.folder,
                    })
                    .collect();
                submit(Request::RemoveSelection(roots));
            }
        } else {
            let ids = state.borrow().snapshot(&ui.get_visible_entries());
            submit(Request::Batch(operation, ids, None));
        }
    });
    ui.on_drag_data(payload);
    let weak = window.as_weak();
    ui.on_handle_drop(move |data, target, commit| {
        let app = weak.unwrap();
        let ui = app.global::<Ui>();
        let Some(drag) = resolve(&data, ui.get_revision()) else {
            return false;
        };
        let state = selection.borrow();
        let group = state.ids.contains(&drag.source);
        if ui.get_busy()
            || ui.get_page() != Page::Files
            || ui.get_panel() != Panel::None
            || drag.source == target
            || (group && (!ui.get_can_move() || state.ids.contains(&target)))
        {
            return false;
        }
        if commit {
            let ids = if group {
                state.snapshot(&ui.get_visible_entries())
            } else {
                vec![drag.source.to_string()]
            };
            send(Request::Batch(Batch::Move, ids, Some(target.into())));
        }
        true
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presentation::model;

    fn rows(ids: &[&str]) -> ModelRc<Entry> {
        model(ids.iter().map(|id| Entry {
            id: (*id).into(),
            owned: *id != "shared",
            complete: *id != "partial",
            ..Default::default()
        }))
    }

    #[test]
    fn desktop_double_click_requires_the_same_file_and_replaces_prior_marks() {
        let mut s = Selection::default();
        let list = rows(&["a", "b", "shared"]);
        assert!(!s.file_click("a".into(), false));
        assert_eq!(s.snapshot(&list), ["a"]);
        assert!(!s.file_click("b".into(), true));
        assert_eq!(s.snapshot(&list), ["b"]);
        assert!(!s.file_click("b".into(), false));
        assert!(s.file_click("b".into(), true));
        s.click(&list, "shared".into(), true, false);
        assert_eq!(s.snapshot(&list), ["b", "shared"]);
        assert!(!s.file_click("shared".into(), false));
        assert!(s.file_click("shared".into(), true));
        assert_eq!(s.snapshot(&list), ["shared"]);
        s.click(&list, "a".into(), false, true);
        assert_eq!(s.snapshot(&list), ["a", "b", "shared"]);
    }

    #[test]
    fn filtered_out_click_cannot_preview_replacement_at_same_index() {
        let mut s = Selection::default();
        s.file_click("a".into(), false);
        let list = rows(&["b"]);
        s.reconcile(&list);
        assert!(!s.file_click("b".into(), true));
        assert_eq!(s.snapshot(&list), ["b"]);
    }

    #[test]
    fn shift_and_filter_follow_visible_ids_not_indices() {
        let mut s = Selection::default();
        let list = rows(&["z", "b", "a", "c"]);
        assert!(!s.click(&list, "b".into(), false, false));
        s.click(&list, "b".into(), true, false);
        s.click(&list, "c".into(), false, true);
        assert_eq!(s.snapshot(&list), ["b", "a", "c"]);
        let filtered = rows(&["c", "z", "b"]);
        assert_eq!(s.reconcile(&filtered), (true, false, true));
        assert_eq!(s.snapshot(&list), ["b", "c"]);
        s.click(&filtered, "c".into(), false, true);
        assert_eq!(s.snapshot(&filtered), ["c", "z", "b"]);
        s.reconcile(&rows(&[]));
        assert!(s.anchor.is_none() && s.ids.is_empty());
    }

    #[test]
    fn sweep_reverses_across_anchor_and_commits_new_shift_origin() {
        let list = rows(&["z", "b", "a", "c", "partial"]);
        let mut s = Selection::default();
        s.click(&list, "z".into(), true, false);
        s.begin("a".into(), false);
        assert!(s.extend(&list, "partial".into()));
        assert_eq!(s.snapshot(&list), ["a", "c", "partial"]);
        assert_eq!(s.reconcile(&list), (false, false, true));
        assert!(!s.extend(&list, "partial".into()));
        s.extend(&list, "b".into());
        assert_eq!(s.snapshot(&list), ["b", "a"]);
        assert_eq!(s.reconcile(&list), (true, false, true));
        s.finish(true);
        s.click(&list, "c".into(), false, true);
        assert_eq!(s.snapshot(&list), ["a", "c"]);
    }

    #[test]
    fn additive_sweep_preserves_overlapping_and_disjoint_marks_on_reversal() {
        let list = rows(&["a", "b", "c", "d", "e"]);
        let mut s = Selection::default();
        for id in ["a", "e"] {
            s.click(&list, id.into(), true, false);
        }
        s.begin("c".into(), true);
        s.extend(&list, "a".into());
        assert_eq!(s.snapshot(&list), ["a", "b", "c", "e"]);
        s.extend(&list, "c".into());
        s.finish(true);
        assert_eq!(s.snapshot(&list), ["a", "c", "e"]);
    }

    #[test]
    fn cancelled_sweep_restores_shift_anchor_and_reconciles_refresh() {
        let list = rows(&["z", "b", "a", "c"]);
        let mut s = Selection::default();
        for id in ["z", "b"] {
            s.click(&list, id.into(), true, false);
        }
        s.begin("a".into(), false);
        s.extend(&list, "c".into());
        s.reconcile(&list);
        assert!(s.finish(false));
        let filtered = rows(&["b", "a", "c"]);
        s.reconcile(&filtered);
        assert_eq!(s.snapshot(&list), ["b"]);
        assert!(!s.extend(&filtered, "c".into()));
        s.click(&filtered, "c".into(), false, true);
        assert_eq!(s.snapshot(&filtered), ["b", "a", "c"]);
    }

    #[test]
    fn mixed_or_incomplete_sources_cannot_be_moved_or_copied() {
        for id in ["shared", "partial"] {
            let list = rows(&["a", id]);
            let mut s = Selection::default();
            s.click(&list, "a".into(), true, false);
            s.click(&list, id.into(), false, false);
            assert_eq!(s.reconcile(&list), (false, false, id == "partial"));
            assert_eq!(s.snapshot(&list), ["a", id]);
        }
    }

    #[test]
    fn deletion_confirmation_keeps_the_fourth_folder_after_selection_refresh() {
        let list = model(["a", "b", "c", "folder"].into_iter().map(|id| Entry {
            id: id.into(),
            owned: true,
            folder: id == "folder",
            ..Default::default()
        }));
        let mut selected = Selection::default();
        for row in list.iter() {
            selected.click(&list, row.id, true, false);
        }
        let (confirmed, folders) = selected.delete_items(&list).unwrap();
        assert!(folders);
        let refreshed = rows(&["a", "b", "c", "new"]);
        assert!(selected.delete_items(&refreshed).is_none());
        selected.reconcile(&refreshed);
        assert_eq!(selected.snapshot(&refreshed), ["a", "b", "c"]);
        assert_eq!(
            confirmed.iter().map(|row| row.id).collect::<Vec<_>>(),
            ["a", "b", "c", "folder"].map(SharedString::from),
        );
        assert!(confirmed.row_data(3).unwrap().folder);
    }

    #[test]
    fn foreign_and_canceled_drags_are_not_sources() {
        assert!(resolve(&DataTransfer::from(SharedString::from("a")), 1).is_none());
        let data = payload("a".into(), 1);
        assert_eq!(resolve(&data, 1).unwrap().source, "a");
        assert!(resolve(&data, 2).is_none());
    }
}
