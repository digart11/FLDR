//! Unified local/cloud transfer center.
//!
//! Renders `state.cloud.transfers` while `state.cloud.show_transfers` is set.
//! Backend (queueing, progress, pause/resume/cancel/retry) already lives in
//! `app/cloud.rs::CloudAction` / the rclone worker; this is display-only.

#[cfg(feature = "provider-host")]
use crate::app::cloud::CloudAction;
use crate::app::App;
use crate::ui::icons::{icon, FldrIcon};
use fldr_core::util::display::format_size;
#[cfg(feature = "provider-host")]
use fldr_model::cloud_model::{Transfer, TransferKind, TransferState};
use fldr_model::ops::{ExtractionStatus, OpState};
use gpui::prelude::*;
use gpui::{deferred, div, px, AnyElement, Context, MouseButton, SharedString, Window};
use gpui_component::scroll::ScrollableElement;
use gpui_component::{h_flex, v_flex, ActiveTheme};

const BAR_W: f32 = 360.;
const ROW_MAX_BYTES_LABEL: f32 = 90.;

impl App {
    pub(crate) fn render_transfer_center(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (popover, fg, muted, border, danger, _success) = {
            let t = cx.theme();
            (
                t.popover,
                t.popover_foreground,
                t.muted_foreground,
                t.border,
                t.danger,
                t.success,
            )
        };
        let view = cx.entity();

        let mut rows = v_flex().gap_2().children(self.network_jobs(cx));
        if self.show_local_transfers {
            for notice in &self.state.ops.recovery_notices {
                rows = rows.child(div().text_xs().text_color(muted).child(notice.clone()));
            }
        }
        let mut local: Vec<_> = self.state.ops.active_ops.iter().collect();
        local.sort_unstable_by_key(|(id, _)| **id);
        for (id, op) in local {
            rows = if let Some(status) = op.extraction.as_deref() {
                let animate = !self.state.settings.disable_animations && !cx.reduce_motion();
                rows.child(extraction_row(*id, op, status, animate, cx))
            } else {
                rows.child(local_transfer_row(*id, op, fg, muted, border, danger))
            };
        }
        if let Some(notice) = &self.state.ops.extraction_notice {
            rows = rows.child(div().text_xs().text_color(fg).child(notice.message.clone()));
        }
        #[cfg(feature = "provider-host")]
        if self.state.cloud.show_transfers {
            for transfer in &self.state.cloud.transfers {
                let account = |id: &str| self.state.cloud.remotes.iter().find(|remote| remote.id == id)
                    .map_or_else(|| id.to_string(), |remote| format!("{} ({id})", remote.name));
                let route = transfer.source.as_ref().map_or_else(|| account(&transfer.remote_id),
                    |source| format!("{} → {}", account(&source.id), account(&transfer.remote_id)));
                rows = rows.child(cloud_transfer_row(
                    transfer, route, fg, muted, border, danger, _success, &view,
                ));
            }
        }

        let header = h_flex().items_center().justify_between().child(
            div()
                .text_sm()
                .text_color(fg)
                .child(rust_i18n::t!("cloud_transfers_title").to_string()),
        );
        let header = header.child({
            let close_view = view.clone();
            div()
                .id("cloud-transfers-close")
                .size(px(20.))
                .rounded(px(crate::ui::RADIUS))
                .flex()
                .items_center()
                .justify_center()
                .text_color(muted)
                .cursor_pointer()
                .hover(move |h| h.bg(border).text_color(fg))
                .child(icon(FldrIcon::X, 11., muted))
                .on_mouse_down(MouseButton::Left, move |_ev, _w, cx| {
                    close_view.update(cx, |this, cx| {
                        this.show_local_transfers = false;
                        this.state.ops.extraction_notice = None;
                        this.net.show = false;
                        cx.notify();
                    });
                })
        });

        deferred(
            div().absolute().bottom(px(24.)).right(px(24.)).child(
                v_flex()
                    .id("cloud-transfers-bar")
                    .gap_2()
                    .w(px(BAR_W))
                    .bg(popover)
                    .text_color(fg)
                    .border_1()
                    .border_color(border)
                    .rounded_lg()
                    .shadow_lg()
                    .occlude()
                    .p_3()
                    .child(header)
                    .child(div().max_h(px(360.)).overflow_y_scrollbar().child(rows)),
            ),
        )
        .into_any_element()
    }
}

fn grouped_count(count: u64) -> String {
    let mut text = count.to_string();
    for index in (1..text.len()).rev().skip(2).step_by(3) {
        text.insert(index, ',');
    }
    text
}

fn extraction_fraction(op: &OpState, status: &ExtractionStatus) -> Option<f32> {
    if status.preparing {
        return None;
    }
    let (done, total) = if status.bytes_known && op.bytes_total > 0 {
        (op.bytes_done, op.bytes_total)
    } else if status.files_known && op.total > 0 {
        (op.done, op.total)
    } else {
        return None;
    };
    Some((done as f32 / total as f32).clamp(0.0, 1.0))
}

fn extraction_details(op: &OpState, status: &ExtractionStatus) -> (String, String) {
    let mut files = grouped_count(op.done);
    if status.files_known {
        files.push_str(" / ");
        files.push_str(&grouped_count(op.total));
    }
    let mut bytes = format_size(op.bytes_done);
    if status.bytes_known {
        bytes.push_str(" / ");
        bytes.push_str(&format_size(op.bytes_total));
    }
    (rust_i18n::t!("inspector_files_count", count = files).into_owned(), bytes)
}

fn extraction_row(
    id: u64,
    op: &OpState,
    status: &ExtractionStatus,
    animate: bool,
    cx: &mut Context<App>,
) -> impl IntoElement {
    use std::sync::atomic::Ordering;
    let theme = cx.theme();
    let (fg, muted, border, danger) = (
        theme.popover_foreground, theme.muted_foreground, theme.border, theme.danger,
    );
    let cancelling = op.cancel.load(Ordering::Relaxed);
    let title = if cancelling {
        rust_i18n::t!("cleanup_cancelling").into_owned()
    } else if status.preparing {
        rust_i18n::t!("fs_sync_preparing_extraction").into_owned()
    } else {
        format!("{} {}…", rust_i18n::t!("fs_sync_extracting"), status.archive)
    };
    let fraction = extraction_fraction(op, status);
    let indicator = if fraction.is_none() || cancelling {
        crate::ui::loading_spinner::loading_spinner(muted, animate)
    } else {
        icon(FldrIcon::Folder, 14., muted)
    };
    let mut content = v_flex().flex_1().min_w_0().gap(px(3.))
        .child(div().text_xs().text_color(fg).truncate().child(title));
    if let Some(file) = op.current_file.file_name().map(|name| name.to_string_lossy().into_owned())
        .or_else(|| status.preparing.then(|| status.archive.clone()))
    {
        content = content.child(div().text_xs().text_color(muted).truncate().child(file));
    }
    if !status.preparing || op.done > 0 || op.bytes_done > 0 {
        let (files, bytes) = extraction_details(op, status);
        content = content.child(
            h_flex().w_full().flex_wrap().justify_between().gap_1().text_xs().text_color(muted)
                .child(files).child(bytes),
        );
    }
    if let Some(value) = fraction {
        content = content.child(div().h(px(3.)).w_full().rounded_full().bg(border).child(
            div().h(px(3.)).rounded_full().bg(danger).w(gpui::relative(value)),
        ));
    }
    if status.stalled() {
        content = content.child(div().text_xs().text_color(fg).child(
            rust_i18n::t!("fs_sync_extract_waiting", seconds = status.idle_seconds).into_owned(),
        ));
    }
    let row = h_flex().id(SharedString::from(format!("local-xfer-row-{id}")))
        .gap_2().items_center().child(indicator).child(content);
    if cancelling {
        return row;
    }
    let cancel = op.cancel.clone();
    let view = cx.entity();
    row.child(
        div().id(SharedString::from(format!("local-xfer-cancel-{id}")))
            .size(px(18.)).flex_shrink_0().rounded(px(crate::ui::RADIUS))
            .flex().items_center().justify_center().cursor_pointer()
            .hover(move |hover| hover.bg(border).text_color(fg))
            .tooltip(|window, cx| {
                gpui_component::tooltip::Tooltip::new(rust_i18n::t!("root_cancel").into_owned())
                    .build(window, cx)
            })
            .child(icon(FldrIcon::X, 10., muted))
            .on_mouse_down(MouseButton::Left, move |_event, _window, cx| {
                cx.stop_propagation();
                cancel.store(true, Ordering::Relaxed);
                view.update(cx, |_, cx| cx.notify());
            }),
    )
}

#[cfg(test)]
mod extraction_tests {
    use super::*;
    use fldr_model::ops::OperationManager;

    #[test]
    fn extraction_displays_measured_counts_and_uses_bytes_first() {
        let mut ops = OperationManager::default();
        let (id, _) = ops.start_extraction("Inkscape".into());
        let op = ops.active_ops.get_mut(&id).unwrap();
        assert_eq!(extraction_fraction(op, op.extraction.as_ref().unwrap()), None);
        op.extraction_progress("Inkscape".into(), false, (1248, Some(5620)), (1024, Some(4096)), "a".into());
        let status = op.extraction.as_ref().unwrap();
        let (files, bytes) = extraction_details(op, status);
        assert!(files.contains("1,248 / 5,620"));
        assert_eq!(bytes, "1 KB / 4 KB");
        assert_eq!(extraction_fraction(op, status), Some(0.25));
        assert_eq!(grouped_count(1_000_000), "1,000,000");
    }

    #[test]
    fn extraction_uses_known_file_count_or_activity_if_bytes_unknown() {
        let mut ops = OperationManager::default();
        let (id, _) = ops.start_extraction("example".into());
        let op = ops.active_ops.get_mut(&id).unwrap();
        op.extraction_progress("example".into(), false, (2, Some(4)), (0, Some(0)), "empty".into());
        assert_eq!(extraction_fraction(op, op.extraction.as_ref().unwrap()), Some(0.5));
        op.extraction_progress("example".into(), false, (3, None), (1500, None), "item".into());
        let status = op.extraction.as_ref().unwrap();
        assert_eq!(extraction_fraction(op, status), None);
        let (files, bytes) = extraction_details(op, status);
        assert!(files.contains('3') && !files.contains('/'));
        assert_eq!(bytes, "1.5 KB");
    }
}

fn local_transfer_row(
    id: u64,
    op: &OpState,
    fg: gpui::Hsla,
    muted: gpui::Hsla,
    border: gpui::Hsla,
    danger: gpui::Hsla,
) -> impl IntoElement {
    let fraction = if op.bytes_total > 0 {
        op.bytes_done as f32 / op.bytes_total as f32
    } else if op.total > 0 {
        op.done as f32 / op.total as f32
    } else {
        0.0
    }
    .clamp(0.0, 1.0);
    let elapsed = op.started_at.elapsed().as_secs_f64();
    let bytes_per_second = if elapsed >= 0.5 {
        (op.bytes_done as f64 / elapsed) as u64
    } else {
        0
    };
    let eta = if bytes_per_second > 0 && op.bytes_total > op.bytes_done {
        Some((op.bytes_total - op.bytes_done) / bytes_per_second)
    } else {
        None
    };
    let file = op
        .current_file
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| op.label.clone());
    let detail = if op.bytes_total > 0 {
        format!(
            "{} / {}",
            format_size(op.bytes_done),
            format_size(op.bytes_total)
        )
    } else {
        format!("{} / {}", op.done.min(op.total), op.total)
    };
    let telemetry = if bytes_per_second > 0 {
        let speed = format!("{}/s", format_size(bytes_per_second));
        eta.map_or(speed.clone(), |seconds| {
            format!("{speed} · {}", format_eta(seconds))
        })
    } else {
        detail
    };
    let cancel = op.cancel.clone();

    h_flex()
        .id(SharedString::from(format!("local-xfer-row-{id}")))
        .gap_2()
        .items_center()
        .child(icon(FldrIcon::Copy, 14., muted))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(2.))
                .child(div().text_xs().text_color(fg).truncate().child(file))
                .child(
                    div().h(px(3.)).w_full().rounded_full().bg(border).child(
                        div()
                            .h(px(3.))
                            .rounded_full()
                            .bg(danger)
                            .w(gpui::relative(fraction)),
                    ),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .w(px(ROW_MAX_BYTES_LABEL))
                .text_xs()
                .text_color(muted)
                .child(telemetry),
        )
        .child(
            div()
                .id(SharedString::from(format!("local-xfer-cancel-{id}")))
                .size(px(18.))
                .rounded(px(crate::ui::RADIUS))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |hover| hover.bg(border).text_color(fg))
                .child(icon(FldrIcon::X, 10., muted))
                .on_mouse_down(MouseButton::Left, move |_event, _window, _cx| {
                    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                }),
        )
}

fn format_eta(seconds: u64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3_600 {
        format!("{}m", seconds.div_ceil(60))
    } else {
        format!("{}h {}m", seconds / 3_600, (seconds % 3_600).div_ceil(60))
    }
}

#[cfg(feature = "provider-host")]
fn cloud_transfer_row(
    t: &Transfer,
    route: String,
    fg: gpui::Hsla,
    muted: gpui::Hsla,
    border: gpui::Hsla,
    danger: gpui::Hsla,
    success: gpui::Hsla,
    view: &gpui::Entity<App>,
) -> impl IntoElement {
    let kind_icon = match t.kind {
        TransferKind::Download => FldrIcon::Download,
        TransferKind::Upload => FldrIcon::ArrowUp,
        TransferKind::RemoteCopy => FldrIcon::Copy,
    };
    let pct = (t.fraction() * 100.0).round() as i32;
    let state_label = match &t.state {
        TransferState::Queued => rust_i18n::t!("cloud_transfer_queued").to_string(),
        TransferState::Running if t.bytes_total > 0 => format!("{pct}%"),
        TransferState::Running => if t.bytes_done > 0 { format_size(t.bytes_done) } else { rust_i18n::t!("cloud_transfer_running").to_string() },
        TransferState::Paused => rust_i18n::t!("cloud_transfer_paused").to_string(),
        TransferState::Pausing => rust_i18n::t!("cloud_transfer_pausing").to_string(),
        TransferState::Cancelling => rust_i18n::t!("cloud_transfer_cancelling").to_string(),
        TransferState::Cancelled => rust_i18n::t!("cloud_transfer_cancelled").to_string(),
        TransferState::Interrupted(_) => rust_i18n::t!("cloud_transfer_interrupted").to_string(),
        TransferState::Done => rust_i18n::t!("cloud_transfer_done").to_string(),
        TransferState::Failed(_) => rust_i18n::t!("cloud_transfer_failed").to_string(),
    };
    let state_color = match &t.state {
        TransferState::Failed(_) | TransferState::Interrupted(_) => danger,
        TransferState::Done => success,
        _ => muted,
    };
    let bar_pct = if t.state == TransferState::Done { 1.0 } else if t.state == TransferState::Running && t.bytes_total == 0 { 0.35 } else { t.fraction().clamp(0.0, 1.0) };
    let id = t.id;

    let mut actions = h_flex().gap_1().flex_shrink_0();
    match &t.state {
        TransferState::Running => {
            actions = actions.child(transfer_btn(
                FldrIcon::Square,
                muted,
                fg,
                border,
                view,
                CloudAction::PauseTransfer(id),
                format!("xfer-pause-{id}"),
            ));
            actions = actions.child(transfer_btn(
                FldrIcon::X,
                muted,
                fg,
                border,
                view,
                CloudAction::CancelTransfer(id),
                format!("xfer-cancel-{id}"),
            ));
        }
        TransferState::Paused | TransferState::Queued => {
            let (button, action, name) = if t.state == TransferState::Queued {
                (FldrIcon::Square, CloudAction::PauseTransfer(id), format!("xfer-pause-{id}"))
            } else {
                (FldrIcon::CaretRight, CloudAction::ResumeTransfer(id), format!("xfer-resume-{id}"))
            };
            actions = actions.child(transfer_btn(
                button,
                muted,
                fg,
                border,
                view,
                action,
                name,
            ));
            actions = actions.child(transfer_btn(
                FldrIcon::X,
                muted,
                fg,
                border,
                view,
                CloudAction::CancelTransfer(id),
                format!("xfer-cancel-{id}"),
            ));
        }
        TransferState::Failed(_) => {
            actions = actions.child(transfer_btn(
                FldrIcon::ArrowClockwise,
                muted,
                fg,
                border,
                view,
                CloudAction::RetryTransfer(id),
                format!("xfer-retry-{id}"),
            ));
        }
        TransferState::Pausing => {
            actions = actions.child(transfer_btn(FldrIcon::X, muted, fg, border, view,
                CloudAction::CancelTransfer(id), format!("xfer-cancel-{id}")));
        }
        TransferState::Done | TransferState::Cancelling | TransferState::Cancelled | TransferState::Interrupted(_) => {}
    }

    // Surface the failure reason: a bare "Failed" label is undebuggable.
    let fail_reason = match &t.state {
        TransferState::Failed(err) | TransferState::Interrupted(err) if !err.is_empty() => Some(err.clone()),
        _ => None,
    };
    h_flex()
        .id(SharedString::from(format!("xfer-row-{id}")))
        .gap_2()
        .items_center()
        .when_some(fail_reason, |row, reason| {
            row.tooltip(move |window, cx| {
                gpui_component::tooltip::Tooltip::new(reason.clone()).build(window, cx)
            })
        })
        .child(icon(kind_icon, 14., muted))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(2.))
                .child(
                    div()
                        .text_xs()
                        .text_color(fg)
                        .truncate()
                        .child(t.label.clone()),
                )
                .child(div().text_xs().text_color(muted).truncate().child(route))
                .child(
                    div().h(px(3.)).w_full().rounded_full().bg(border).child(
                        div()
                            .h(px(3.))
                            .rounded_full()
                            .bg(state_color)
                            .w(gpui::relative(bar_pct)),
                    ),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .w(px(ROW_MAX_BYTES_LABEL))
                .text_xs()
                .text_color(state_color)
                .child(state_label),
        )
        .child(actions)
}

#[allow(clippy::too_many_arguments)]
#[cfg(feature = "provider-host")]
fn transfer_btn(
    ic: FldrIcon,
    muted: gpui::Hsla,
    fg: gpui::Hsla,
    border: gpui::Hsla,
    view: &gpui::Entity<App>,
    action: CloudAction,
    id: String,
) -> impl IntoElement {
    let view = view.clone();
    div()
        .id(SharedString::from(id))
        .size(px(18.))
        .rounded(px(crate::ui::RADIUS))
        .flex()
        .items_center()
        .justify_center()
        .text_color(muted)
        .cursor_pointer()
        .hover(move |h| h.bg(border).text_color(fg))
        .child(icon(ic, 10., muted))
        .on_mouse_down(MouseButton::Left, move |_ev, _w, cx| {
            let action = action.clone();
            view.update(cx, |this, cx| {
                this.handle_cloud_action(action);
                cx.notify();
            });
        })
}
