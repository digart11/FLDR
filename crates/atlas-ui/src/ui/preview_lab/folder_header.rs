//! Isolated native render check. Run with ui-lab, FLDR_HEADER_LAB and ATLAS_PREVIEW_LAB.
use crate::{app::App, input::action::Action};
use atlas_model::settings::ViewMode;
use gpui::{px, size, Entity, Window};
use std::{path::PathBuf, time::Duration};

pub(super) fn install(view: &Entity<App>, window: &mut Window, cx: &mut gpui::App, directory: PathBuf) {
    let handle = window.window_handle();
    let view = view.clone();
    cx.spawn(async move |cx| {
        let result: anyhow::Result<()> = async {
            handle.update(cx, |_, _, cx| view.update(cx, |app, cx| {
                app.state.settings.disable_animations = true;
                app.state.overlay.show_getting_started = false;
                if !app.state.settings.folder_header { app.set_folder_header(true); }
                cx.notify();
            }))?;
            for (step, (mode, width, theme)) in [
                (ViewMode::Details, 1280., "Slate Mist Glass"),
                (ViewMode::Grid, 980., "Porcelain Glow Glass"),
                (ViewMode::List, 820., "Copper Dusk"),
                (ViewMode::Tree, 980., "Violet Veil Glass"),
                (ViewMode::Miller, 1280., "Evergreen Bloom Glass"),
                (ViewMode::Details, 1280., "Copper Haze Glass"),
                (ViewMode::Details, 1280., "Clearline Glass"),
            ].into_iter().enumerate() {
                cx.background_executor().timer(Duration::from_millis(500)).await;
                handle.update(cx, |_, window, cx| {
                    window.resize(size(px(width), px(740.)));
                    view.update(cx, |app, cx| -> anyhow::Result<()> {
                        let id = app.state.focused_tile;
                        app.process_actions([Action::SetTheme(theme.into()), Action::SetViewMode(mode)]);
                        let op = app.state.tab_states[&id].last_nav_op_id;
                        match step {
                            1 => {
                                let summary = app.state.tab_states.get_mut(&id).unwrap().folder_summary();
                                anyhow::ensure!(summary.hidden_files == 1 && summary.counts.iter().sum::<usize>() == 10);
                                app.header_click(id, op, Some(1), cx);
                                anyhow::ensure!(app.flat_visible_indices(id).len() == 1);
                            }
                            2 => {
                                app.header_click(id, op, Some(1), cx);
                                app.header_click(id, op, None, cx);
                                anyhow::ensure!(app.flat_visible_indices(id).len() == 10);
                            }
                            3 => app.header_click(id, op, None, cx),
                            4 => app.header_click(id, op, Some(6), cx),
                            5 => app.process_actions([Action::SplitHorizontalFocused]),
                            6 => {
                                let panes = app.state.pane_tree.visible_panes();
                                anyhow::ensure!(panes.len() == 2);
                                let categories: Vec<_> = panes.iter().map(|p| app.state.tab_states[p].category).collect();
                                anyhow::ensure!(categories.contains(&Some(6)) && categories.contains(&None));
                            }
                            _ => {}
                        }
                        cx.notify();
                        Ok(())
                    })
                })??;
                cx.background_executor().timer(Duration::from_millis(350)).await;
                handle.update(cx, |_, window, cx| -> anyhow::Result<()> {
                    for _ in 0..2 { window.refresh(); window.draw(cx).clear(cx); }
                    window.render_to_image()?.save(directory.join(format!("header-{step}.png")))?;
                    Ok(())
                })??;
            }
            let root = directory.join("fixtures");
            for (step, expected) in [(0, (2, 1)), (1, (1, 2)), (2, (1, 1))] {
                match step {
                    0 => std::fs::write(root.join("created.rs"), [])?,
                    1 => std::fs::rename(root.join("created.rs"), root.join("renamed.jpg"))?,
                    _ => std::fs::rename(root.join("renamed.jpg"), directory.join("moved.jpg"))?,
                }
                cx.background_executor().timer(Duration::from_millis(700)).await;
                handle.update(cx, |_, _, cx| view.update(cx, |app, _| -> anyhow::Result<()> {
                    for id in app.state.pane_tree.visible_panes() {
                        let summary = app.state.tab_states.get_mut(&id).unwrap().folder_summary();
                        anyhow::ensure!((summary.counts[6], summary.counts[1]) == expected,
                            "watch step {step} pane {id:?} {summary:?}");
                    }
                    Ok(())
                }))??;
            }
            handle.update(cx, |_, _, cx| view.update(cx, |app, cx| {
                let pane = app.state.focused_tile;
                app.new_tab_with_path(pane, root.clone());
                let tab = app.state.focused_tile;
                for _ in 0..4 {
                    app.navigate(tab, root.join("Empty"));
                    app.navigate(tab, root.clone());
                }
                app.navigate(tab, root.join("Empty"));
                cx.notify();
            }))?;
            cx.background_executor().timer(Duration::from_millis(900)).await;
            handle.update(cx, |_, window, cx| -> anyhow::Result<()> {
                view.update(cx, |app, _| -> anyhow::Result<()> {
                    anyhow::ensure!(app.state.tab_states.len() >= 3);
                    let tab = &app.state.tab_states[&app.state.focused_tile];
                    anyhow::ensure!(tab.entries.is_empty() && tab.category.is_none()
                        && tab.load_state == atlas_model::tab::LoadState::Loaded);
                    Ok(())
                })?;
                window.refresh();
                window.draw(cx).clear(cx);
                window.render_to_image()?.save(directory.join("header-7.png"))?;
                Ok(())
            })??;
            Ok(())
        }.await;
        let _ = std::fs::write(directory.join("header-result.txt"), format!("{result:?}"));
        let _ = cx.update(|cx| cx.quit());
    }).detach();
}
