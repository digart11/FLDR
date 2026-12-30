"""Group 2 source wiring checks. These do not claim runtime/UI validation."""
from pathlib import Path
import unittest
ROOT = Path(__file__).resolve().parents[1]
def src(path):
    return (ROOT / path).read_text(encoding="utf-8")
UI = "crates/fldr-ui/src/"
class Group2Wiring(unittest.TestCase):
    def test_sidebar_has_three_region_ownership_and_small_window_fallback(self):
        text = src(UI + "ui/sidebar.rs")
        for marker in ["sidebar-fixed-navigation", "sidebar-middle-scroll", "sidebar-three-regions", "layout.minimum_height * zoom", "sidebar-drop-zone-expand", "height: shelf_height"]:
            self.assertIn(marker, text)
        self.assertIn("SectionKind::Places | SectionKind::Drives", text)
        self.assertIn("middle = middle.child(section_view)", text)
        self.assertIn('let mut middle = v_flex().w_full().h_auto().flex_none()', text)
        self.assertIn('when(layout.overflow && show_dock, |outer| outer.overflow_y_scroll()', text)
        self.assertNotIn('sidebar-recent-scroll', text)
        self.assertIn("drive_display_label(&drive.mount_point, &drive.label)", text)
        self.assertIn("ink.progress(frac, bar_color)", text)
    def test_drop_zone_stays_a_fixed_sibling_and_uses_a_neutral_border(self):
        text = src(UI + "ui/sidebar.rs")
        self.assertIn('.child(middle).vertical_scrollbar(&self.scroll))', text)
        self.assertIn('.child(sidebar_drop_zone(', text)
        self.assertIn('drop_border.saturation = 0.0', text)
        self.assertIn('.border_1().border_color(drop_border.opacity(', text)
        self.assertIn('height: shelf_height', text)
        self.assertNotIn('border_color(accent.opacity(if drag_over', text)
    def test_tabs_keep_width_and_have_explicit_overflow(self):
        text = src(UI + "ui/views/tabs_bar_element.rs")
        self.assertIn("const WIDTH: f32 = 190.", src(UI + "ui/tab_shape.rs"))
        for marker in ["tab_shape::WIDTH * zoom", "tab_shape::OVERLAP * zoom",
                       "tab_shape::page_size(tab_area, zoom)", "TabHit::PreviousPage", "TabHit::NextPage", "tab_overflow::page_start", "shape_text_truncated", "TabHit::Close", "commit_tab_reorder"]:
            if marker == "commit_tab_reorder":
                self.assertIn(marker, src(UI + "ui/dock/render.rs"))
            else:
                self.assertIn(marker, text)
        self.assertNotIn("Progressive Disclosure", text)
        self.assertIn("last_tab_right = geoms.iter().filter(|geom| geom.visible)", text)
        self.assertIn("tab_overflow::new_tab_x(last_tab_right", text)
        self.assertIn("tab_shape::polygon(", text)
        self.assertIn("tab_shape::contains(&hit_shapes", text)
        self.assertIn("let material = if tab.is_active { active_bg }", text)
        self.assertIn("address_policy::inactive_reduction(weight)", text)
        self.assertIn("paint_material(window, origin, &partition.tabs[layer], material)", text)
        self.assertIn("partition.inactive_contours(active_layer)", text)
        self.assertLess(text.index("paint_inactive_tab_outlines("), text.index("paint_tab_outline("))
    def test_commands_use_existing_actions_and_check_selection_destination_and_clipboard(self):
        text = src(UI + "ui/chrome.rs")
        for action in ["NavigateBack", "NavigateForward", "NavigateUp", "Copy", "Cut", "Paste", "Delete", "CreateFolderFocused", "CreateTextFileFocused", "OpenPropertiesFocused", "OpenTerminal"]:
            self.assertIn("Action::" + action, text)
        for marker in ["selected_paths_for_pane(pane_id)", "writable && has_clipboard", "if !enabled { return; }", "this.activate_tab(pane_id)", "file-command-overflow"]:
            self.assertIn(marker, text)
        self.assertIn("Action::OpenSearchInPlace", src(UI + "ui/palette/specs.rs"))
        self.assertIn("this.process_actions(vec![Action::OpenSearchInPlace])", src(UI + "ui/root.rs"))
        self.assertIn("IsClipboardFormatAvailable", src(UI + "dnd/windows/ole_clipboard.rs"))
    def test_removed_section_four_does_not_replace_existing_pane_status(self):
        self.assertIn('format!("filter-status-{}", pane_id.0)', src(UI + "ui/chrome.rs"))
        self.assertIn('let status_text = format!("{}/{}", visible.len(), col.entries.len())', src(UI + "ui/views/miller_dg.rs"))
    def test_geometry_uses_existing_storage_atomic_writes_and_background_io(self):
        startup = src(UI + "app/startup.rs")
        for marker in ["observe_window_bounds", "from_millis(750)", "background_executor().spawn", "save_settings_if_current"]:
            self.assertIn(marker, startup)
        launcher = src(UI + "lib.rs")
        self.assertIn("first_session.as_ref().and_then(|session| session.geometry.as_ref())", launcher)
        self.assertIn(".or(settings.window_geometry.as_ref())", launcher)
        self.assertIn("ui::window_geometry::restore(geometry, cx)", launcher)
        text = src(UI + "ui/window_geometry.rs")
        for marker in ["display.uuid()", "cx.primary_display()", "display.visible_bounds()", "fit_to_monitor", "is_window_minimized"]:
            self.assertIn(marker, text)
        config = src("crates/fldr-core/src/util/config.rs")
        self.assertIn('save_settings_at(&config_dir().join("settings.json"), settings)', config)
        save = config.split('fn save_settings_at(', 1)[1].split('fn write_json', 1)[0]
        self.assertLess(save.index('current != state.expected'), save.index('write_atomic_locked(&backup, old)?'))
        self.assertLess(save.index('write_atomic_locked(&backup, old)?'), save.index('write_atomic_locked(path, &bytes)?'))
        self.assertIn('temporary.persist(path)', config)
    def test_native_drag_uses_shell_bitmap_and_preserves_ole_payload_guard(self):
        image = src(UI + "dnd/windows/drag_image.rs")
        for marker in ["InitializeFromBitmap", "SIID_FOLDER", "SIID_DOCNOASSOC", "if count > 1", "count.to_string()", "GetDpiForWindow", "DeleteObject"]:
            self.assertIn(marker, image)
        self.assertNotIn("premultiplied BGRA", image)
        self.assertIn("drag_image::begin", src(UI + "dnd/windows/mod.rs"))
        loop = src(UI + "dnd/windows/mod.rs")
        self.assertLess(loop.index("DoDragDrop(&data_obj"), loop.index("drop(image_session)"))
        data = src(UI + "dnd/windows/data_object.rs")
        self.assertIn("CopyStgMedium(medium)", data)
        self.assertIn("CopyStgMedium(&entry.medium)", data)
        self.assertIn("dynamic_stream_survives_caller_release_and_replacement", data)
        self.assertIn("target.DragOver", image)
        self.assertIn("target.DragLeave", image)
        self.assertIn("target.Drop", image)
        self.assertIn("DRAGDROP_S_USEDEFAULTCURSORS", src(UI + "dnd/windows/drop_source.rs"))
        self.assertIn("AnyDrag::new(DragNoop", src(UI + "ui/drag.rs"))
        self.assertIn("FldrIcon::Folder", src(UI + "ui/root.rs"))
    def test_text_policy_retains_backend_transparency_guard_and_user_font(self):
        renderer = src("vendor/gpui-ce/crates/gpui/src/window.rs")
        self.assertIn("fn should_use_subpixel_rendering", renderer)
        self.assertIn(".is_transparent()", renderer)
        for view in ["list_dg.rs", "grid_dg.rs"]:
            self.assertIn("name_font.weight = gpui::FontWeight::SEMIBOLD", src(UI + "ui/views/" + view))
        self.assertIn('"Segoe UI"', src(UI + "ui/settings_palette/mod.rs"))
        self.assertIn('.font_family(self.state.settings.font_family.clone())', src(UI + "ui/root.rs"))
        self.assertIn('.recommended_rendering_mode(font_id, font_size)', renderer)
    def test_alternating_rows_are_opt_in_and_list_only_with_state_priority(self):
        model = src("crates/fldr-model/src/settings.rs")
        self.assertIn("alternating_row_colors: false", model)
        text = src(UI + "ui/views/list_dg.rs")
        self.assertIn("if !settings.alternating_row_colors { return None; }", text)
        self.assertIn("color.alpha = crate::ui::appearance_policy::stripe_alpha(settings.alternating_row_strength)", text)
        self.assertIn("let mut color = cx.theme().foreground;", text)
        self.assertLess(text.index("if cell.selected && !cell.editing"), text.index("} else if (cell.pos % self.rows) % 2 == 1"))
        for name in ["grid_dg.rs", "details_element.rs", "tree_dg.rs", "miller_dg.rs"]:
            self.assertNotIn("alternating_row", src(UI + "ui/views/" + name))
    def test_optional_column_separators_use_real_columns_only_in_details(self):
        settings = src("crates/fldr-model/src/settings.rs")
        self.assertIn("detail_column_separators: false", settings)
        self.assertIn("detail_separator_strength: 0.15", settings)
        paint = src(UI + "ui/views/detail_separators.rs")
        for marker in ["if !settings.detail_column_separators", "layout.columns", "column.x", "cx.theme().border", "window.scale_factor()"]:
            self.assertIn(marker, paint)
        body = src(UI + "ui/views/details_element.rs")
        self.assertIn("detail_separators::paint(&app, &prepaint.layout", body)
        self.assertLess(body.index("detail_separators::paint"), body.index("let bg = if sel"))
        self.assertIn("detail_separators::paint(&app, &layout_snap", src(UI + "ui/views/details_header_element.rs"))
        for view in ["list_dg.rs", "grid_dg.rs", "tree_dg.rs", "miller_dg.rs"]:
            self.assertNotIn("detail_separators::paint", src(UI + "ui/views/" + view))
        controls = src(UI + "ui/settings_palette/mod.rs")
        self.assertIn('id: "detail-column-separators"', controls)
        self.assertIn('id: "detail-separator-strength"', controls)
    def test_device_delete_intercepts_bound_escape_before_general_cleanup(self):
        root = src(UI + "ui/root.rs").split("_: &crate::CloseOverlays,", 1)[1]
        self.assertLess(root.index("this.dismiss_portable_delete("),
                        root.index("this.process_actions(vec![Action::CloseOverlays])"))
        pane = src(UI + "ui/views/portable.rs")
        dismiss = pane.split("fn dismiss_portable_delete(", 1)[1].split("fn portable_key(", 1)[0]
        for guard in ["focused_tile", "modal_overlay_active()", "portable_path(t)",
                      "Some(Edit::Delete(_))", "Command::Dismiss"]:
            self.assertIn(guard, dismiss)
        self.assertNotIn("Command::Confirm", dismiss)
        confirm = pane.split('Button::new("confirm-device-delete")', 1)[1].split("let panel =", 1)[0]
        for guard in ["w.is_window_active()", "fresh_delete_click(event)",
                      "Arc::ptr_eq(&expected, current)", "portable_command(t, ConfirmDelete,"]:
            self.assertIn(guard, confirm)
        snapshot = pane.split("impl DeleteSelection {", 1)[1].split("struct PortableTools", 1)[0]
        for guard in ["Arc::ptr_eq(&self.epoch, epoch)", "indices.len() == selection.selected.len()",
                      ".all(|i| selection.selected.contains(i))"]:
            self.assertIn(guard, snapshot)
        submit = pane.split("ConfirmDelete => {", 1)[1].split("Confirm => {", 1)[0]
        for guard in ["b.cancel.is_some()", "b.jobs.retired()", "!snapshot.current(&b.epoch, &b.selection)",
                      "b.edit = None", "Request::Delete(items)"]:
            self.assertIn(guard, submit)
        self.assertEqual(pane.count("Request::Delete(items)"), 1)
        self.assertIn("Edit::Delete(_) => return", pane)
        self.assertIn('"enter" if !matches!(edit, Edit::Delete(_))', pane)
    def test_icon_spacing_changes_label_and_retains_existing_range(self):
        for locale in ["en.yml", "en-US.yml"]:
            self.assertIn('settings_grid_spacing: "Icon Spacing"', src("crates/fldr-ui/locales/" + locale))
        setting = src(UI + "ui/settings_palette/mod.rs").split('id: "grid-spacing",', 1)[1].split("SettingDef {", 1)[0]
        for marker in ["min: 4.0", "max: 48.0", "step: 2.0", "settings.grid_spacing"]:
            self.assertIn(marker, setting)
    def test_theme_editor_keeps_fork_save_discard_and_existing_color_schema(self):
        text = src(UI + "ui/theme_editor.rs")
        self.assertIn("Role::List => cx.theme().colors.list,", text)
        for marker in ["fork_config", "editor.saved = editor.config.clone()", "register_custom_theme(editor.saved)", "save_custom_theme", "config.colors.list_active", "config.colors.accent_foreground", "config.colors.sidebar_foreground", "config.colors.border"]:
            self.assertIn(marker, text)
if __name__ == "__main__":
    unittest.main(verbosity=2)
