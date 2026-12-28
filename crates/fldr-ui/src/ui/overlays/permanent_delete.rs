//! One pending selection per window. Only a fresh affirmative action can
//! release its paths to the existing delete worker.
use super::scrim::scrim_base;
use crate::app::App;
use crate::ui::icons::{icon, FldrIcon};
use gpui::prelude::*;
use gpui::{
    deferred, div, px, AnyElement, ClickEvent, Context, FocusHandle, FontWeight, KeyDownEvent,
    MouseButton, MouseDownEvent, Window,
};
use gpui_component::{h_flex, v_flex, ActiveTheme, Icon, IconName};
use std::path::PathBuf;

const KEY_CONTEXT: &str = "FLDRPermanentDelete";

pub(crate) struct PermanentDelete {
    paths: Vec<PathBuf>,
    yes_selected: bool,
    focus: Option<FocusHandle>,
}

impl PermanentDelete {
    // gpui-component's Root dispatches Tab actions before key-down listeners.
    // Only here, leave both keystrokes for the modal's guarded key handler.
    pub(crate) fn key_bindings() -> [gpui::KeyBinding; 2] {
        ["tab", "shift-tab"]
            .map(|key| gpui::KeyBinding::new(key, gpui::NoAction, Some(KEY_CONTEXT)))
    }

    pub(crate) fn request(pending: &mut Option<Self>, paths: Vec<PathBuf>) {
        if pending.is_none() && !paths.is_empty() {
            *pending = Some(Self {
                paths,
                yes_selected: true,
                focus: None,
            });
        }
    }

    pub(crate) fn resolve(pending: &mut Option<Self>, yes: bool) -> Option<Vec<PathBuf>> {
        let request = pending.take()?;
        yes.then_some(request.paths)
    }

    pub(crate) fn focus(&mut self, cx: &mut Context<App>) -> FocusHandle {
        self.focus.get_or_insert_with(|| cx.focus_handle()).clone()
    }

    fn key(&mut self, event: &KeyDownEvent, focused: bool) -> Option<bool> {
        let key = event.keystroke.key.as_str();
        if key == "escape" {
            return Some(false);
        }
        // GPUI maps the previous-key-state bit from WM_KEYDOWN to is_held.
        // A menu or palette can itself have been invoked with Enter.
        if !focused || event.is_held {
            return None;
        }
        match key {
            "enter" | "space" if !event.keystroke.modifiers.modified() => Some(self.yes_selected),
            "tab" | "left" | "right" | "up" | "down" => {
                self.yes_selected = !self.yes_selected;
                None
            }
            _ => None,
        }
    }
}

// Use a complete left click. Ignore a release from the menu, the second
// click of a double-click and keyboard-generated clicks on key-up.
pub(crate) fn fresh_click(event: &ClickEvent) -> bool {
    match event {
        ClickEvent::Mouse(click) => {
            click.down.button == MouseButton::Left
                && click.up.button == MouseButton::Left
                && click.down.click_count == 1
                && !click.down.first_mouse
        }
        ClickEvent::Touch(tap) => tap.tap_count == 1 && !tap.long_press,
        ClickEvent::Keyboard(_) => false,
    }
}

impl App {
    pub(crate) fn handle_permanent_delete_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Capture before remappable shortcuts and before any button synthesizes
        // a click. No activation is possible until the dialog has taken focus.
        cx.stop_propagation();
        window.prevent_default();
        let Some(dialog) = &mut self.permanent_delete else {
            return;
        };
        let focused = window.is_window_active()
            && dialog.focus.as_ref().is_some_and(|f| f.is_focused(window));
        let previous = dialog.yes_selected;
        if let Some(yes) = dialog.key(event, focused) {
            self.resolve_permanent_delete(yes);
            cx.notify();
        } else if dialog.yes_selected != previous {
            cx.notify();
        }
    }

    pub(super) fn render_permanent_delete(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dialog = self.permanent_delete.as_mut()?;
        let focus = dialog.focus(cx);
        let count = dialog.paths.len();
        let selected = dialog.yes_selected;
        let t = cx.theme();
        let (bg, fg, muted, border) = (
            t.popover,
            t.popover_foreground,
            t.muted_foreground,
            t.border,
        );
        let (accent, accent_fg, hover, danger) =
            (t.primary, t.primary_foreground, t.primary_hover, t.danger);

        let button = |yes: bool, label: String| {
            h_flex()
                .id(if yes { "permanent-yes" } else { "permanent-no" })
                .min_w(px(80.))
                .justify_center()
                .px_3()
                .py_1()
                .rounded_md()
                .border_1()
                .cursor_pointer()
                .when(yes == selected, |s| {
                    s.track_focus(&focus)
                        .bg(accent)
                        .text_color(accent_fg)
                        .border_color(accent)
                        .hover(move |h| h.bg(hover))
                })
                .when(yes != selected, |s| {
                    s.border_color(border).hover(move |h| h.bg(border))
                })
                .child(label)
                .on_click(cx.listener(move |app, event: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    if !yes || (fresh_click(event) && window.is_window_active()) {
                        app.resolve_permanent_delete(yes);
                        cx.notify();
                    }
                }))
        };

        let footer = h_flex()
            .justify_end()
            .gap_2()
            .child(button(true, rust_i18n::t!("confirm_yes").to_string()))
            .child(button(false, rust_i18n::t!("confirm_no").to_string()));
        let panel = v_flex()
            // Give each request its own click state, even if reopened immediately.
            .id(&focus)
            .key_context(KEY_CONTEXT)
            .w(px(420.))
            .max_w_full()
            .bg(bg)
            .text_color(fg)
            .border_1()
            .border_color(border)
            .rounded_lg()
            .shadow_lg()
            .occlude()
            .p_4()
            .gap_3()
            .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .size_5()
                            .text_color(danger),
                    )
                    .child(
                        div()
                            .flex_1()
                            .text_lg()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(rust_i18n::t!("root_delete_permanently").to_string()),
                    )
                    .child(
                        div()
                            .id("permanent-close")
                            .rounded_md()
                            .p_1()
                            .cursor_pointer()
                            .hover(move |h| h.bg(border))
                            .child(icon(FldrIcon::X, 14., muted))
                            .on_click(cx.listener(|app, _, _, cx| {
                                cx.stop_propagation();
                                app.resolve_permanent_delete(false);
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .text_sm()
                    .child(rust_i18n::t!("confirm_permanent_delete", count = count).to_string()),
            )
            .when(count == 1, |s| {
                s.child(
                    div()
                        .truncate()
                        .text_sm()
                        .text_color(muted)
                        .child(dialog.paths[0].to_string_lossy().into_owned()),
                )
            })
            .child(footer);
        let scrim = scrim_base("scrim-permanent-delete".into(), false)
            .occlude()
            .on_any_mouse_down(cx.listener(|app, event: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
                if event.button == MouseButton::Left {
                    app.resolve_permanent_delete(false);
                    cx.notify();
                }
            }))
            .child(panel);
        Some(deferred(scrim).priority(6).into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // No filesystem or Shell calls. Exercise the same one-shot decision used by the UI.
    fn pending() -> Option<PermanentDelete> {
        let mut request = None;
        PermanentDelete::request(&mut request, vec!["one".into(), "dwa".into()]);
        request
    }

    fn key(name: &str, held: bool) -> KeyDownEvent {
        KeyDownEvent {
            keystroke: gpui::Keystroke::parse(name).unwrap(),
            is_held: held,
            prefer_character_input: false,
        }
    }

    #[test]
    fn tab_traversal_stays_local_only_while_the_dialog_has_focus() {
        let mut map = gpui::Keymap::default();
        // Stand in for the component library's private Root tab actions.
        map.add_bindings([
            gpui::KeyBinding::new("tab", crate::NextTab, Some("Root")),
            gpui::KeyBinding::new("shift-tab", crate::PrevTab, Some("Root")),
        ]);
        map.add_bindings(PermanentDelete::key_bindings());
        let stack = ["Root", "FLDRModal", KEY_CONTEXT]
            .map(|context| gpui::KeyContext::parse(context).unwrap());
        for name in ["tab", "shift-tab"] {
            let input = [key(name, false).keystroke];
            assert_eq!(map.bindings_for_input(&input, &stack[..2]).0.len(), 1);
            assert!(map.bindings_for_input(&input, &stack).0.is_empty());
        }
    }

    #[test]
    fn every_locale_preserves_count_and_distinct_choices() {
        use rust_i18n::Backend as _;

        let catalog = crate::locale::Catalog::new();
        // The loader also indexes reference_keys.json, the translation
        // worksheet. It has no user-facing language or flat string keys.
        for locale in catalog
            .available_locales()
            .into_iter()
            .filter(|l| *l != "reference_keys")
        {
            let label = |key| {
                catalog
                    .translate(locale, key)
                    .unwrap_or_else(|| panic!("missing {locale}.{key}"))
            };
            assert!(
                label("confirm_permanent_delete").contains("%{count}"),
                "{locale}"
            );
            assert_ne!(label("confirm_yes"), label("confirm_no"), "{locale}");
        }
    }

    #[test]
    fn yes_is_initial_and_releases_only_the_original_selection_once() {
        let mut request = pending();
        PermanentDelete::request(&mut request, vec!["replacement".into()]);
        let dialog = request.as_mut().unwrap();
        assert!(dialog.yes_selected);
        let yes = dialog.key(&key("enter", false), true).unwrap();
        assert_eq!(
            PermanentDelete::resolve(&mut request, yes),
            Some(vec![PathBuf::from("one"), PathBuf::from("dwa")])
        );
        assert_eq!(PermanentDelete::resolve(&mut request, true), None);
        PermanentDelete::request(&mut request, Vec::new());
        assert!(request.is_none());
    }

    #[test]
    fn opening_keys_and_repeats_cannot_confirm() {
        let mut dialog = pending().unwrap();
        for name in ["enter", "space", "shift-delete", "tab"] {
            assert_eq!(dialog.key(&key(name, false), false), None);
            assert_eq!(dialog.key(&key(name, true), true), None);
        }
        for name in [
            "shift-enter",
            "ctrl-enter",
            "alt-space",
            "delete",
            "backspace",
        ] {
            assert_eq!(dialog.key(&key(name, false), true), None);
        }
        assert_eq!(dialog.key(&key("enter", false), true), Some(true));
    }

    #[test]
    fn escape_close_and_navigating_to_no_discard_the_request() {
        for direction in ["tab", "shift-tab", "left", "right", "up", "down"] {
            let mut request = pending();
            let dialog = request.as_mut().unwrap();
            assert_eq!(dialog.key(&key(direction, false), true), None);
            let yes = dialog.key(&key("enter", false), true).unwrap();
            assert_eq!(PermanentDelete::resolve(&mut request, yes), None);
            assert!(request.is_none());
        }
        let mut request = pending();
        let yes = request
            .as_mut()
            .unwrap()
            .key(&key("escape", false), true)
            .unwrap();
        assert_eq!(PermanentDelete::resolve(&mut request, yes), None);
        assert!(request.is_none());
        let mut request = pending();
        assert_eq!(PermanentDelete::resolve(&mut request, false), None);
        assert_eq!(PermanentDelete::resolve(&mut request, true), None);
    }

    #[test]
    fn only_a_new_complete_pointer_click_can_activate_yes() {
        assert!(!fresh_click(&ClickEvent::Keyboard(Default::default())));
        let mut click = gpui::MouseClickEvent::default();
        click.down.click_count = 1;
        assert!(fresh_click(&ClickEvent::Mouse(click.clone())));
        click.down.click_count = 2;
        assert!(!fresh_click(&ClickEvent::Mouse(click.clone())));
        click.down.click_count = 1;
        click.up.button = MouseButton::Right;
        assert!(!fresh_click(&ClickEvent::Mouse(click)));
    }
}
