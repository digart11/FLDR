//! CPU-only navigation benchmark. No I/O or UI initialization.
//! cargo run --offline --locked --profile release-perf -p fldr-model --example navigation_bench
use fldr_model::{
    file_entry::{EntryDirectory, FileEntry, FileKind},
    location::Location,
    settings::ViewMode,
    tab::{filter_visible_entries, MillerColumn, SelectionState, TabState},
};
use std::{ffi::OsStr, hint::black_box, sync::Arc, time::Instant};

fn measure(name: &str, mut op: impl FnMut() -> usize) {
    let expected = black_box(op());
    let mut times = [0u128; 15];
    for elapsed in &mut times {
        let start = Instant::now();
        let result = black_box(op());
        *elapsed = start.elapsed().as_nanos();
        assert_eq!(result, expected);
    }
    times.sort_unstable();
    println!("{name},{},{expected}", times[times.len() / 2]);
}

fn main() {
    const ROWS: usize = 100_000;
    let directory = EntryDirectory::new("navigation".into());
    let entries: Arc<[FileEntry]> = (0..ROWS).map(|i| {
        let kind = if i % 5 == 0 { FileKind::Dir } else { FileKind::File };
        let prefix = if i % 16 == 0 { "R\u{e9}sum\u{e9}" } else { "Report" };
        let name = format!("{prefix}-{i:06}-January-review.txt");
        FileEntry::from_directory_child(OsStr::new(&name), directory.clone(), kind, None, None, false)
    }).collect();

    let mut state = TabState::default();
    state.set_entries(entries.clone());
    let visible = state.visible_indices_shared();
    let mut selection = SelectionState::default();
    println!("operation,median_ns,check");
    measure("keyboard", || {
        selection.navigate(black_box(ROWS - 2), &visible, false, false, None);
        selection.keyboard_cursor.unwrap()
    });
    measure("click", || {
        selection.select(black_box(ROWS - 3), &visible, false, false);
        selection.selection_anchor.unwrap()
    });
    measure("filter", || {
        let (indices, counts) = filter_visible_entries(&entries, black_box("rp 79"), true, true);
        assert_eq!(indices.len(), counts.files_shown + counts.folders_shown);
        black_box(indices).len()
    });
    measure("type_to_select_miss", || {
        usize::from(state.select_typed_prefix(&ViewMode::Details, black_box("zzz"), false))
    });
    measure("tree_rows", || black_box(state.visible_tree_rows_snapshot()).len());
    measure("miller_load", || {
        let mut column = MillerColumn::new(Location::Directory("navigation".into()));
        column.set_entries(entries.clone());
        column.refresh_visibility("", true, true);
        black_box(column.visible_indices("", true, true)).len()
    });
}
