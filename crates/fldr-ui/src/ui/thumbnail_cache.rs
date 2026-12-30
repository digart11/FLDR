//! Byte-budgeted LRU. Reads promote entries, including reads from canvas paint.
use gpui::{RenderImage, RenderImageParams};
use std::cell::RefCell;
use std::sync::{Arc, Weak};
use std::path::{Path, PathBuf};

use super::thumbs::ThumbState;

pub(crate) struct ThumbnailCache {
    inner: RefCell<Cache<ThumbState>>,
    // Keep only identifiers and weak references. The pixels may be dropped immediately.
    retired: RefCell<Vec<(Weak<RenderImage>, RenderImageParams)>>,
}

struct Cache<V> {
    entries: lru::LruCache<PathBuf, (V, usize)>,
    bytes: usize,
    budget: usize,
}

impl<V> Cache<V> {
    fn new(budget: usize) -> Self {
        Self { entries: lru::LruCache::unbounded(), bytes: 0, budget }
    }

    fn trim(&mut self, target: usize, mut retire: impl FnMut(&V)) {
        while self.bytes > target {
            let Some((_, (old, evicted))) = self.entries.pop_lru() else { break; };
            retire(&old);
            self.bytes = self.bytes.saturating_sub(evicted);
        }
    }

    fn insert(&mut self, key: PathBuf, value: V, bytes: usize, mut retire: impl FnMut(&V)) {
        if let Some((old, previous)) = self.entries.pop(&key) {
            retire(&old);
            self.bytes = self.bytes.saturating_sub(previous);
        }
        // An image larger than the entire budget must not flush the hot cache.
        if bytes > self.budget { return; }
        self.trim(self.budget - bytes, retire);
        self.bytes += bytes;
        self.entries.put(key, (value, bytes));
    }
}

impl ThumbnailCache {
    pub(crate) fn new(megabytes: usize) -> Self {
        Self {
            inner: RefCell::new(Cache::new(megabytes.clamp(1, 4096) * 1024 * 1024)),
            retired: RefCell::default(),
        }
    }

    // Apply live preference changes and return to the configured ceiling on
    // activation. Reducing the limit preserves the most recently used images.
    pub(crate) fn set_budget(&self, configured_mb: usize, inactive: bool, visible: usize) {
        let configured = configured_mb.clamp(1, 4096) * 1024 * 1024;
        // Leave room for the displayed 256px grid plus keys and sentinels.
        // A viewport larger than a fixed cold budget would evict and decode
        // its own images continuously. Never exceed the user's setting.
        let viewport = visible.saturating_mul(264 * 1024).saturating_add(2 * 1024 * 1024);
        let budget = if inactive { configured.min(viewport.max(32 * 1024 * 1024)) } else { configured };
        let mut cache = self.inner.borrow_mut();
        if cache.budget == budget { return; }
        cache.budget = budget;
        cache.trim(budget, |old| self.retire(old));
    }

    pub(crate) fn has_decode_headroom(&self) -> bool {
        let cache = self.inner.borrow();
        // Reserve one maximum native thumbnail per background admission slot.
        cache.budget.saturating_sub(cache.bytes) >= 3 * 264 * 1024
    }

    fn retire(&self, state: &ThumbState) {
        let ThumbState::Ready(image) = state else { return };
        self.retire_image(image);
    }

    /// Register an image for release once its owners and cached scenes let go.
    /// A device thumbnail can register here at creation without a filesystem key.
    pub(crate) fn retire_image(&self, image: &Arc<RenderImage>) {
        let mut retired = self.retired.borrow_mut();
        for frame_index in 0..image.frame_count() {
            retired.push((Arc::downgrade(image), RenderImageParams { image_id: image.id, frame_index }));
        }
    }

    // Other consumers (e.g. the inspector ring) can still own the image. Cached pane
    // scenes can reference its sprite even after the final Arc has gone away.
    pub(crate) fn release_retired(&self, mut release: impl FnMut(&RenderImageParams) -> bool) {
        self.retired.borrow_mut().retain(|(image, params)| {
            image.strong_count() != 0 || !release(params)
        });
    }

    pub(crate) fn contains_key(&self, path: &Path) -> bool {
        self.inner.borrow_mut().entries.get(path).is_some_and(|(state, _)| {
            !matches!(state, ThumbState::Missing(retry_at) if std::time::Instant::now() >= *retry_at)
        })
    }

    pub(crate) fn get(&self, path: &Path) -> Option<ThumbState> {
        self.inner.borrow_mut().entries.get(path).map(|(value, _)| value.clone())
    }

    pub(crate) fn begin_loading(&self, path: PathBuf) {
        let retry = matches!(self.get(&path), Some(ThumbState::Missing(_)));
        self.insert(path, ThumbState::Loading { retry });
    }

    pub(crate) fn insert(&self, path: PathBuf, state: ThumbState) {
        let bytes = match &state {
            ThumbState::Ready(image) => {
                let size = image.size(0);
                (u32::from(size.width) as usize).saturating_mul(u32::from(size.height) as usize).saturating_mul(4)
            }
            _ => 0,
        };
        // Charge keys and failed/loading sentinels too, to bound non-image entries.
        let cost = bytes.saturating_add(path.as_os_str().len().saturating_mul(2)).saturating_add(128);
        self.inner.borrow_mut().insert(path, state, cost, |old| self.retire(old));
    }

    pub(crate) fn remove(&self, path: &Path) {
        let mut cache = self.inner.borrow_mut();
        if let Some((old, bytes)) = cache.entries.pop(path) {
            self.retire(&old);
            cache.bytes = cache.bytes.saturating_sub(bytes);
        }
    }

    pub(crate) fn clear(&self) {
        let mut cache = self.inner.borrow_mut();
        for (_, (state, _)) in cache.entries.iter() {
            self.retire(state);
        }
        cache.entries.clear();
        cache.bytes = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::{Cache, ThumbState, ThumbnailCache};
    use crate::ui::inspector::rgba_to_render_image;

    #[test]
    fn eco_budget_drops_cold_entries_and_restores_the_configured_limit() {
        const MIB: usize = 1024 * 1024;
        let cache = ThumbnailCache::new(128);
        for key in ["cold", "hot"] {
            cache.inner.borrow_mut().insert(key.into(), ThumbState::Loading { retry: false }, 20 * MIB, |_| {});
        }
        cache.set_budget(128, true, 256);
        assert!(cache.inner.borrow().budget > 64 * MIB);
        assert!(cache.has_decode_headroom());
        cache.set_budget(128, true, 0);
        assert!(!cache.contains_key(std::path::Path::new("cold")));
        assert!(cache.contains_key(std::path::Path::new("hot")));
        cache.set_budget(8, true, 256);
        assert_eq!(cache.inner.borrow().budget, 8 * MIB);
        assert_eq!(cache.inner.borrow().bytes, 0);
        cache.set_budget(128, false, 0);
        assert_eq!(cache.inner.borrow().budget, 128 * MIB);
    }

    #[test]
    fn portable_thumbnail_retires_without_a_filesystem_key() {
        let cache = ThumbnailCache::new(1);
        let image = rgba_to_render_image(&[0; 4], 1, 1).unwrap();
        let id = image.id;
        cache.retire_image(&image);
        cache.release_retired(|_| panic!("still owned by the device pane"));
        drop(image);
        let mut released = Vec::new();
        cache.release_retired(|frame| {
            released.push((frame.image_id, frame.frame_index));
            true
        });
        assert_eq!(released, vec![(id, 0)]);
        cache.release_retired(|_| panic!("duplicate release"));
    }

    #[test]
    fn retired_thumbnails_protect_live_owners_and_cached_scenes() {
        let cache = ThumbnailCache::new(1);
        let path = std::path::PathBuf::from("test.bmp");
        let image = rgba_to_render_image(&[0; 4], 1, 1).unwrap();
        let id = image.id;
        cache.insert(path.clone(), ThumbState::Ready(image.clone()));
        cache.remove(&path);
        cache.release_retired(|_| panic!("still owned by another view"));
        drop(image);
        let mut attempts = 0;
        for available in [false, true, true] {
            cache.release_retired(|params| {
                assert_eq!(params.image_id, id);
                assert_eq!(params.frame_index, 0);
                attempts += 1;
                available
            });
        }
        assert_eq!(attempts, 2);
    }

    #[test]
    fn evictions_replacements_and_clear_retire_only_uploaded_candidates() {
        let cache = ThumbnailCache::new(1);
        let pixels = vec![0; 384 * 384 * 4];
        let image = || rgba_to_render_image(&pixels, 384, 384).unwrap();
        let first = image();
        let second = image();
        let third = image();
        let expected = [first.id, second.id, third.id];
        cache.insert("a".into(), ThumbState::Ready(first));
        cache.insert("b".into(), ThumbState::Ready(second)); // evicts a
        cache.insert("b".into(), ThumbState::Ready(third)); // replaces b
        cache.begin_loading("pending".into());
        cache.clear();
        let mut ids = Vec::new();
        cache.release_retired(|frame| {
            ids.push(frame.image_id);
            true
        });
        assert_eq!(ids, expected);
        cache.release_retired(|_| panic!("duplicate release"));
    }

    #[test]
    fn evicts_cold_entries_by_bytes_and_preserves_promoted_entries() {
        let mut cache = Cache::new(10);
        cache.insert("a".into(), 1, 4, |_| {});
        cache.insert("b".into(), 2, 4, |_| {});
        cache.entries.get(std::path::Path::new("a"));
        cache.insert("c".into(), 3, 5, |_| {});
        assert!(cache.entries.contains(std::path::Path::new("a")));
        assert!(!cache.entries.contains(std::path::Path::new("b")));
        assert_eq!(cache.bytes, 9);
        cache.insert("oversized".into(), 4, 11, |_| {});
        assert_eq!(cache.entries.len(), 2);
        cache.insert("a".into(), 5, 2, |_| {});
        assert_eq!(cache.bytes, 7);
    }
}
