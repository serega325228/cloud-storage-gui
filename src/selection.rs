use std::{cell::RefCell, collections::HashSet, rc::Rc};

use slint::{ComponentHandle, DataTransfer, Model, ModelExt, ModelRc, SharedString};

use crate::{Action, App, Batch, Entry, Page, Panel, Request, Ui};

#[derive(Default)]
struct Selection {
    ids: HashSet<SharedString>,
    anchor: Option<SharedString>,
}

impl Selection {
    fn click(
        &mut self,
        rows: &ModelRc<Entry>,
        id: SharedString,
        toggle: bool,
        range: bool,
    ) -> bool {
        if range && let Some(anchor) = &self.anchor {
            let start = rows.iter().position(|row| row.id == *anchor);
            let end = rows.iter().position(|row| row.id == id);
            if let (Some(a), Some(b)) = (start, end) {
                if !toggle {
                    self.ids.clear();
                }
                self.ids.extend(
                    rows.iter()
                        .skip(a.min(b))
                        .take(a.abs_diff(b) + 1)
                        .map(|row| row.id),
                );
                return true;
            }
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

    fn reconcile(&mut self, rows: &ModelRc<Entry>) -> (bool, bool) {
        let mut owned = true;
        let mut shared = true;
        let mut present = HashSet::with_capacity(self.ids.len());
        if !self.ids.is_empty() {
            for row in rows.iter().filter(|row| self.ids.contains(&row.id)) {
                owned &= row.owned && row.complete;
                shared &= !row.owned && row.complete;
                present.insert(row.id);
            }
        }
        self.ids = present;
        self.anchor = self.anchor.take().filter(|id| self.ids.contains(id));
        (
            owned && !self.ids.is_empty(),
            shared && (1..=100).contains(&self.ids.len()),
        )
    }

    fn publish(&mut self, ui: &Ui<'_>) {
        let (can_move, can_copy) = self.reconcile(&ui.get_visible_entries());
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
        state.borrow_mut().publish(&ui);
    });
    let weak = window.as_weak();
    let state = selection.clone();
    ui.on_row_pressed(move |id, toggle, range| {
        let app = weak.unwrap();
        let ui = app.global::<Ui>();
        if ui.get_busy() {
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
        state.ids = ui.get_visible_entries().iter().map(|row| row.id).collect();
        state.anchor = ui.get_visible_entries().row_data(0).map(|row| row.id);
        state.publish(&ui);
    });
    let weak = window.as_weak();
    let state = selection.clone();
    let send = Rc::new(send);
    let submit = send.clone();
    ui.on_batch(move |operation| {
        let app = weak.unwrap();
        let ids = state
            .borrow()
            .snapshot(&app.global::<Ui>().get_visible_entries());
        submit(Request::Batch(operation, ids, None));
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
    fn shift_and_filter_follow_visible_ids_not_indices() {
        let mut s = Selection::default();
        let list = rows(&["z", "b", "a", "c"]);
        assert!(!s.click(&list, "b".into(), false, false));
        s.click(&list, "b".into(), true, false);
        s.click(&list, "c".into(), false, true);
        assert_eq!(s.snapshot(&list), ["b", "a", "c"]);
        let filtered = rows(&["c", "z", "b"]);
        assert_eq!(s.reconcile(&filtered), (true, false));
        assert_eq!(s.snapshot(&list), ["b", "c"]);
        s.click(&filtered, "c".into(), false, true);
        assert_eq!(s.snapshot(&filtered), ["c", "z", "b"]);
        s.reconcile(&rows(&[]));
        assert!(s.anchor.is_none() && s.ids.is_empty());
    }

    #[test]
    fn mixed_or_incomplete_sources_cannot_be_moved_or_copied() {
        for id in ["shared", "partial"] {
            let list = rows(&["a", id]);
            let mut s = Selection::default();
            s.click(&list, "a".into(), true, false);
            s.click(&list, id.into(), false, false);
            assert_eq!(s.reconcile(&list), (false, false));
            assert_eq!(s.snapshot(&list), ["a", id]);
        }
    }

    #[test]
    fn foreign_and_canceled_drags_are_not_sources() {
        assert!(resolve(&DataTransfer::from(SharedString::from("a")), 1).is_none());
        let data = payload("a".into(), 1);
        assert_eq!(resolve(&data, 1).unwrap().source, "a");
        assert!(resolve(&data, 2).is_none());
    }
}
