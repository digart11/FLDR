use super::{App, Command, Edit, SelectionState, ViewMode};
use gpui::{Context, FocusHandle, Focusable, KeyDownEvent, ScrollStrategy, Window};

/// GPUI resolves bound actions before raw key listeners. Keep the shared
/// shortcuts, but let the device listing own movement and its own editor.
impl App {
    pub(crate) fn portable_key_context(&self) -> Option<&'static str> {
        let t = self.state.focused_tile;
        let path = self.portable_path(t)?;
        if self
            .portable
            .tabs
            .get(&t)
            .is_some_and(|b| &b.path == path && b.edit.is_some())
        {
            Some("FLDRModal")
        } else {
            Some("FLDR Portable")
        }
    }

    pub(crate) fn portable_editor_focus(&self, cx: &Context<Self>) -> Option<FocusHandle> {
        let t = self.state.focused_tile;
        let b = self.portable.tabs.get(&t)?;
        (self.portable_path(t) == Some(&b.path)
            && matches!(b.edit, Some(Edit::Rename(_) | Edit::Create)))
        .then(|| b.input.read(cx).focus_handle(cx))
    }

    pub(crate) fn portable_key(
        &mut self,
        ev: &KeyDownEvent,
        text: bool,
        w: &mut Window,
        c: &mut Context<Self>,
    ) -> bool {
        let t = self.state.focused_tile;
        let k = &ev.keystroke;
        let key = k.key.as_str();
        let m = k.modifiers;
        if let Some(claim) = self.active_claim() {
            if !matches!(claim, crate::ui::overlay_focus::OverlayClaim::SearchFilter)
                || text
                || !matches!(key, "enter" | "up" | "down")
            {
                return false;
            }
        }
        if !self
            .portable
            .tabs
            .get(&t)
            .is_some_and(|b| self.portable_path(t) == Some(&b.path))
        {
            return false;
        }
        let grid = self
            .tab_data_for(t)
            .is_some_and(|tab| tab.view_mode == ViewMode::Grid);
        let Some(b) = self.portable.tabs.get_mut(&t) else {
            return false;
        };
        if let Some(edit) = &b.edit {
            // Only the explicit confirmation button may submit a permanent deletion.
            let delete = matches!(edit, Edit::Delete(_));
            if let Some(cmd) =
                editor_command(key, delete, m.control || m.alt || m.shift || m.platform)
            {
                self.portable_command(t, cmd, w, c);
                return true;
            }
            return delete || !text;
        }
        if text || m.alt || m.platform {
            return false;
        }
        // Backspace, Alt+Up, history, refresh and Quick View use shared handlers.
        // Keep Ctrl+Page shortcuts available to the tab strip.
        if matches!(
            key,
            "up" | "down" | "left" | "right" | "home" | "end" | "pageup" | "pagedown"
        ) && !(m.control && key.starts_with("page"))
        {
            if !grid && !m.shift && !m.control {
                match key {
                    "left" => {
                        self.process_actions([super::Action::NavigateUp(t)]);
                        return true;
                    }
                    "right" => {
                        if b.idle()
                            && b.selection.selected.len() == 1
                            && b.selection
                                .selected
                                .iter()
                                .any(|&i| b.rows.get(i).is_some_and(|o| o.folder))
                        {
                            self.portable_command(t, Command::Open, w, c);
                        }
                        return true;
                    }
                    _ => {}
                }
            }
            // Provisional rows can reorder. Never create a selection in a stale epoch.
            if !b.idle() || b.visible.is_empty() {
                return true;
            }
            let scroll = self.scroll_handles.get(&t).cloned().unwrap_or_default();
            let rows = {
                let s = scroll.0.borrow();
                let height = s.base_handle.line_scroll_height().map_or(0., f32::from);
                if height > 0. {
                    (f32::from(s.base_handle.bounds().size.height) / height).floor() as usize
                } else {
                    1
                }
            };
            if let Some(row) = move_cursor(
                &mut b.selection,
                &b.visible,
                b.columns,
                rows,
                key,
                m.shift,
                m.control,
            ) {
                scroll.scroll_to_item(row, ScrollStrategy::Nearest);
                self.notify_pane(t, c);
                c.notify();
            }
            return true;
        }
        if m.control && !m.shift && key == "a" {
            if b.idle() {
                b.selection.toggle_all_visible(&b.visible);
                self.notify_pane(t, c);
                c.notify();
            }
            return true;
        }
        let cmd = match (m.control, m.shift, key) {
            (false, false, "escape") if b.cancel.is_some() => Command::Stop,
            (false, false, "escape") => {
                b.selection.clear();
                Command::Dismiss
            }
            _ => match listing_command(key, m.control, m.shift) {
                Some(cmd) => cmd,
                None => return false,
            },
        };
        self.portable_command(t, cmd, w, c);
        true
    }
}

fn listing_command(key: &str, ctrl: bool, shift: bool) -> Option<Command> {
    Some(match (ctrl, shift, key) {
        (true, false, "c") => Command::Copy,
        (true, false, "v") => Command::Paste,
        (true, true, "n") => Command::Create,
        (false, false, "delete") => Command::Delete,
        (false, false, "f2") => Command::Rename,
        (false, false, "enter") => Command::Open,
        (false, false, "space") => Command::Preview,
        _ => return None,
    })
}

fn editor_command(key: &str, delete: bool, modified: bool) -> Option<Command> {
    match (key, modified) {
        ("escape", false) => Some(Command::Dismiss),
        ("enter", false) if !delete => Some(Command::Confirm),
        _ => None,
    }
}

fn move_cursor(
    selection: &mut SelectionState,
    visible: &[usize],
    columns: usize,
    rows: usize,
    key: &str,
    shift: bool,
    ctrl: bool,
) -> Option<usize> {
    let last = visible.len().checked_sub(1)?;
    let cols = columns.max(1);
    let page = cols.saturating_mul(rows.max(1));
    let pos = selection
        .keyboard_cursor
        .or(selection.last_clicked_index)
        .and_then(|i| visible.iter().position(|&v| v == i));
    let next = match (key, pos) {
        ("home", _) => 0,
        ("end", _) => last,
        (_, None) => 0,
        ("up", Some(i)) => i.saturating_sub(cols),
        ("down", Some(i)) => i.saturating_add(cols).min(last),
        ("pageup", Some(i)) => i.saturating_sub(page),
        ("pagedown", Some(i)) => i.saturating_add(page).min(last),
        ("left", Some(i)) => i.saturating_sub(1),
        ("right", Some(i)) => (i + 1).min(last),
        _ => return None,
    };
    selection.navigate(visible[next], visible, shift, ctrl, None);
    Some(next / cols)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pane_bindings_yield_to_device_and_modal() {
        let predicate = gpui::KeyBindingContextPredicate::parse("FLDR && !Portable").unwrap();
        let allows = |name| predicate.eval(&[gpui::KeyContext::parse(name).unwrap()]);
        assert!(allows("FLDR"));
        assert!(!allows("FLDR Portable"));
        assert!(!allows("FLDRModal"));
    }

    #[test]
    fn details_uses_filtered_order_and_shift_anchor() {
        let mut s = SelectionState::default();
        let v = [9, 3, 8, 2, 4];
        assert_eq!(move_cursor(&mut s, &[], 1, 3, "end", false, false), None);
        for (key, shift, index, count) in [
            ("down", false, 0, 1),
            ("down", true, 1, 2),
            ("pagedown", true, 4, 5),
            ("pageup", true, 1, 2),
            ("up", true, 0, 1),
            ("end", false, 4, 1),
            ("home", false, 0, 1),
        ] {
            assert_eq!(
                move_cursor(&mut s, &v, 1, 3, key, shift, false),
                Some(index)
            );
            assert_eq!(s.keyboard_cursor, Some(v[index]));
            assert_eq!(s.selected.len(), count);
            assert!(s.selected.contains(&v[index]));
        }
    }

    #[test]
    fn grid_scrolls_by_rows_and_clamps_short_last_row() {
        let mut s = SelectionState::default();
        let v: Vec<_> = (10..21).collect();
        for (key, index) in [
            ("home", 0),
            ("right", 1),
            ("down", 4),
            ("up", 1),
            ("left", 0),
            ("pagedown", 6),
            ("pagedown", 10),
            ("down", 10),
            ("pageup", 4),
            ("end", 10),
            ("home", 0),
        ] {
            assert_eq!(
                move_cursor(&mut s, &v, 3, 2, key, false, false),
                Some(index / 3)
            );
            assert_eq!(s.keyboard_cursor, Some(v[index]));
        }
    }

    #[test]
    fn mutations_only_route_through_existing_commands_and_delete_never_confirms() {
        assert!(listing_command("c", true, false) == Some(Command::Copy));
        assert!(listing_command("v", true, false) == Some(Command::Paste));
        assert!(listing_command("f2", false, false) == Some(Command::Rename));
        assert!(listing_command("delete", false, false) == Some(Command::Delete));
        assert!(listing_command("delete", false, true).is_none());
        assert!(listing_command("c", true, true).is_none());
        assert!(editor_command("enter", false, false) == Some(Command::Confirm));
        for key in ["delete", "enter", "space", "v", "down", "backspace"] {
            assert!(editor_command(key, true, false).is_none());
            assert!(editor_command(key, true, true).is_none());
        }
        assert!(editor_command("escape", true, false) == Some(Command::Dismiss));
        assert!(editor_command("escape", false, false) == Some(Command::Dismiss));
    }
}
