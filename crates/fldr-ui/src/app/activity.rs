//! Event-driven window policy. No timer while active or after the one Eco deadline.
use super::App;
use gpui::{Context, Window};
use std::time::{Duration, Instant};

const ECO_DELAY: Duration = Duration::from_secs(5);

fn trim_spare<T>(rows: &mut Vec<T>) {
    // Avoid reallocating a large, nearly full directory to save a few bytes.
    if rows.capacity().saturating_sub(rows.len()) > rows.len().max(256) {
        rows.shrink_to_fit();
    }
}

fn trim_listing(tab: &mut fldr_model::tab::TabState) {
    // The listing itself is an Arc<[FileEntry]> with no spare capacity.
    // Never clone shared snapshots or discard selection/scroll state.
    trim_spare(&mut tab.omitted);
    trim_spare(&mut tab.type_labels);
    if let Some(rows) = std::sync::Arc::get_mut(&mut tab.visible) {
        trim_spare(rows);
    }
}

fn remaining(start: Option<Instant>, now: Instant) -> Option<Duration> {
    start.map(|t| ECO_DELAY.saturating_sub(now.saturating_duration_since(t)))
}

impl App {
    pub(super) fn eco_delay(&self) -> Option<Duration> {
        remaining(self.inactive_since, Instant::now())
    }

    fn minimized(&self) -> bool {
        #[cfg(windows)]
        { self.hwnd.is_some_and(crate::dnd::windows::is_window_minimized) }
        #[cfg(not(windows))]
        { false }
    }

    pub(crate) fn sync_window_activity(&mut self, window: &Window, cx: &mut Context<Self>) {
        let minimized = self.minimized();
        self.apply_activity(minimized || !window.is_window_active(), minimized, cx);
    }

    fn update_thumbnail_budget(&self) {
        let visible = if self.eco_cleared && !self.stats_minimized {
            self.thumb_wanted.lock().unwrap_or_else(|e| e.into_inner()).len()
        } else { 0 };
        self.thumb_textures.set_budget(self.state.settings.thumbnail_cache_mb, self.eco_cleared, visible);
    }

    fn apply_activity(&mut self, inactive: bool, minimized: bool, cx: &mut Context<Self>) {
        let eco = self.state.settings.eco_mode;
        let changed = (inactive, minimized, eco)
            != (self.was_inactive, self.stats_minimized, self.last_eco_mode);
        if !changed {
            if !self.eco_cleared { self.update_thumbnail_budget(); }
            return;
        }
        let restoring = self.stats_minimized && !minimized;
        let resume_images = self.was_inactive && self.last_eco_mode && (!inactive || !eco);
        self.was_inactive = inactive;
        self.stats_minimized = minimized;
        self.last_eco_mode = eco;
        if !eco || !inactive {
            self.inactive_since = None;
            self.eco_cleared = false;
        } else if !self.eco_cleared && self.inactive_since.is_none() {
            self.inactive_since = Some(Instant::now());
        }
        self.update_thumbnail_budget();
        if minimized {
            self.thumb_demand.retain(&self.thumb_wanted, |_| false);
        }
        self.statistics_activity_changed(cx);
        if restoring || resume_images {
            self.notify_all_panes(cx);
            cx.notify();
        }
        // Re-evaluate the existing maintenance deadline on activation, even
        // when no other task or rendered frame is pending.
        crate::ui_wake::wake();
    }

    pub(super) fn maintain_window_activity(&mut self, cx: &mut Context<Self>) -> bool {
        // Windows can minimize an already inactive window without WM_ACTIVATE.
        let minimized = self.minimized();
        if self.stats_minimized != minimized || self.last_eco_mode != self.state.settings.eco_mode {
            self.apply_activity(minimized || self.was_inactive, minimized, cx);
        }
        if self.eco_delay() != Some(Duration::ZERO) { return false; }
        self.inactive_since = None;
        self.eco_cleared = true;
        self.update_thumbnail_budget();
        self.preview_textures.clear();
        self.multi_textures.clear();
        self.tree_rows_cache.clear();
        self.details_row_texts = Default::default();
        self.details_row_rings.clear();
        for tab in self.state.tab_states.values_mut() {
            trim_listing(tab);
        }
        tracing::info!("eco_mode: trimmed inactive listing and image caches");
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eco_deadline_disarms_on_activation_or_cleanup() {
        let t = Instant::now();
        assert_eq!(remaining(Some(t), t + Duration::from_secs(2)), Some(Duration::from_secs(3)));
        assert_eq!(remaining(Some(t), t + ECO_DELAY), Some(Duration::ZERO));
        assert_eq!(remaining(None, t + ECO_DELAY), None);
    }

    #[test]
    fn eco_trim_preserves_shared_listing_and_reclaims_only_spare_storage() {
        use std::sync::Arc;
        let mut tab = fldr_model::tab::TabState::default();
        let listing = tab.entries.clone();
        tab.type_labels = Vec::with_capacity(8000);
        tab.type_labels.push("Folder".into());
        tab.visible = Arc::new(Vec::with_capacity(9000));
        let visible = tab.visible.clone();
        trim_listing(&mut tab);
        assert!(Arc::ptr_eq(&listing, &tab.entries));
        assert!(Arc::ptr_eq(&visible, &tab.visible));
        assert_eq!(tab.type_labels, ["Folder"]);
        assert!(tab.type_labels.capacity() < 8000);
        drop(visible);
        trim_listing(&mut tab);
        assert_eq!(tab.visible.capacity(), 0);
    }
}
