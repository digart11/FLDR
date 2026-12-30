use super::*;
use std::{cmp::Reverse, collections::BinaryHeap};

type Best = BinaryHeap<Reverse<(i64, Reverse<PathBuf>)>>;

fn candidate(best: &mut Best, limit: usize, score: i64, path: impl FnOnce() -> PathBuf) {
    if best.len() >= limit
        && best
            .peek()
            .is_some_and(|Reverse((minimum, _))| *minimum > score)
    {
        return;
    }
    best.push(Reverse((score, Reverse(path()))));
    if best.len() > limit {
        best.pop();
    }
}

fn rank(q: &str, s: &str) -> Option<i64> {
    let lower;
    let text = if s.bytes().any(|c| c.is_ascii_uppercase() || c >= 128) {
        lower = s.to_lowercase();
        lower.as_str()
    } else {
        s
    };
    // Preserve exact, stem and filename-prefix intent before pruning to a
    // page. The picker cannot recover a high quality candidate discarded here.
    if q == text {
        return Some(100_000);
    }
    let stem = text.rsplit_once('.').map_or(text, |(name, _)| name);
    if q == stem {
        return Some(90_000 - text.len() as i64);
    }
    if text.starts_with(q) {
        return Some(80_000 - text.len() as i64);
    }
    if text.contains(q) {
        return Some(70_000 - text.len() as i64);
    }
    if adjacent_swap(q, stem) || adjacent_swap(q, text) {
        return Some(60_000 - text.len() as i64);
    }
    crate::search::name::fuzzy_score(q, text)
}

fn adjacent_swap(q: &str, candidate: &str) -> bool {
    if q.len() < 4 || q.len() != candidate.len() {
        return false;
    }
    let mut a = q.chars();
    let mut b = candidate.chars();
    while let (Some(x), Some(y)) = (a.next(), b.next()) {
        if x != y {
            return a.next() == Some(y) && b.next() == Some(x) && a.eq(b);
        }
    }
    false
}

// Require parent tokens in order. The final token is ranked against the
// filename separately, so the page mask need only include that suffix.
fn parents_match(mut parent: &str, tokens: &[&str]) -> bool {
    for token in tokens {
        let Some((_, rest)) = parent.split_once(*token) else { return false };
        parent = rest;
    }
    true
}

// On a rolled-back batch the committed catalog is still useful. Include
// newly reported names with the same ranking and final access checks. Only
// follow a newly arrived directory, never recursively rescan an indexed root.
// The budget limits total live work for this query, not persistent coverage.
fn pending_names(
    scope: &Scope,
    root: &Path,
    cache: &Path,
    show_hidden: bool,
    cancelled: &impl Fn() -> bool,
    mut accept: impl FnMut(PathBuf, bool),
) {
    use std::os::windows::fs::MetadataExt;
    let Some(watch) = &scope.watching else { return };
    if watch.retry.lock().unwrap().is_none() { return; }
    let mut paths = {
        let queued = watch.paths.lock().unwrap();
        let applying = watch.applying.lock().unwrap();
        queued.union(&applying).filter(|p| p.starts_with(root) && p.as_path() != root)
            .take(MAX_CHANGES).cloned().collect::<BTreeSet<_>>()
    };
    let mut scratch = vec![0; 8192];
    let mut budget = MAX_CHANGES;
    while let Some(path) = paths.pop_first() {
        if cancelled() { break; }
        if path.components().count() >= 256 || under_cache(&path, cache) { continue; }
        let Ok(relative) = path.strip_prefix(&scope.root) else { continue };
        // Reject excluded ancestors *before* opening their descendants. A
        // recursive notification is never permission to disclose a name.
        let mut current = scope.root.clone();
        if !relative.components().all(|component| {
            let std::path::Component::Normal(name) = component else { return false };
            let Some(s) = name.to_str() else { return false };
            if s.contains(':') || s.eq_ignore_ascii_case("$Recycle.Bin")
                || s.eq_ignore_ascii_case("System Volume Information")
                || (!show_hidden && s.starts_with('.')) { return false; }
            current.push(name);
            if crate::fs::scan_policy::is_scan_excluded(&current) { return false; }
            let Ok(meta) = std::fs::symlink_metadata(&current) else { return false };
            let flags = meta.file_attributes();
            !fldr_win_space::directory::skip_statistics_entry(flags)
                && (show_hidden || flags & 6 == 0)
                && (current == path || StatisticsCursor::open(&current).is_ok())
        }) { continue; }
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        if meta.is_dir() && budget > 0 {
            let Ok(mut cursor) = StatisticsCursor::open(&path) else { continue };
            if scope.tree.dirs.get(&path).is_none_or(|d| Some(d.identity) != cursor.identity()) {
                while budget > 0 && !cancelled() {
                    let Some(Ok(entry)) = cursor.next_entry(&mut scratch) else { break };
                    budget -= 1;
                    paths.insert(path.join(entry.name));
                }
            }
        }
        accept(path, meta.is_dir());
    }
}

#[cfg(test)]
pub(super) fn find(
    state: &Shared,
    base: Option<&Path>,
    q: &str,
    show_hidden: bool,
    limit: usize,
    folder_search: bool,
    cancelled: &impl Fn() -> bool,
) -> Result<Option<Vec<(PathBuf, bool)>>> {
    find_checked(state, base, q, show_hidden, limit, folder_search, cancelled, &mut true)
}

pub(super) fn find_checked(
    state: &Shared,
    base: Option<&Path>,
    q: &str,
    show_hidden: bool,
    limit: usize,
    folder_search: bool,
    cancelled: &impl Fn() -> bool,
    complete: &mut bool,
) -> Result<Option<Vec<(PathBuf, bool)>>> {
    if state.paused.load(Ordering::Acquire) || limit == 0 {
        return Ok(None);
    }
    let base = base.map(key);
    let revision = state.revision.load(Ordering::Acquire);
    let roots = state.roots();
    let mut live = Vec::new();
    let mut db = None;
    let mut page_error = None;
    let mut unavailable = false;
    let mut files = Best::new();
    let mut dirs = Best::new();
    let mut covered = false;
    let q = q.trim().to_lowercase();
    if q.is_empty() {
        return Ok(Some(vec![]));
    }
    let q = if !folder_search && q.contains(['/', '\\']) {
        q.replace(['/', '\\'], " ")
    } else { q };
    let q = q.trim();
    if q.is_empty() {
        return Ok(Some(vec![]));
    }
    let mask = store::mask(q);
    let tokens: Vec<_> = q.split_whitespace().collect();
    let mut visited = 0;
    for scope in roots {
        let root = base.as_deref().unwrap_or(&scope.root);
        if !scope.tree.dirs.contains_key(root) {
            continue;
        }
        if !safe(&scope.root)
            || identity(&scope.root) != Some(scope.tree.dirs[&scope.root].identity)
        {
            *complete = false;
            continue;
        }
        if folder_search && scope.watching.as_ref().is_none_or(|w| !w.reader_ready()) {
            return Ok(None);
        }
        if let Some(watch) = &scope.watching {
            *complete &= watch.reader_ready();
            live.push(watch.clone());
        } else {
            *complete = false;
        }
        *complete &= scope.tree.dirs[root].summary.missing == 0;
        if folder_search {
            if root.ancestors().skip(1).any(|p| {
                p.join(".ignore").is_file()
                    || p.join(".gitignore").is_file()
                    || p.join(".git").exists()
            }) {
                return Ok(None);
            }
        }
        covered = true;
        // The map is ordered by components. One hidden prefix replaces
        // repeated ancestor lookups for every descendant.
        let mut hidden_branch: Option<&Path> = None;
        for (path, dir) in scope
            .tree
            .dirs
            .range(root.to_owned()..)
            .take_while(|(p, _)| p.starts_with(root))
        {
            if cancelled() {
                return Ok(Some(Vec::new()));
            }
            if folder_search && (dir.ignore_rules || dir.partial) {
                return Ok(None);
            }
            if !show_hidden {
                if hidden_branch.is_some_and(|p| path.starts_with(p)) {
                    continue;
                }
                hidden_branch = None;
                if path != root && dir.hidden {
                    hidden_branch = Some(path);
                    continue;
                }
            }
            if path != root || base.is_none() {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    let score = rank(&q, name).or_else(|| {
                        (!folder_search && tokens.len() > 1)
                            .then(|| {
                                let parent = path.parent()?.to_string_lossy().to_lowercase();
                                if !parents_match(&parent, &tokens[..tokens.len() - 1]) {
                                    return None;
                                }
                                rank(tokens.last()?, name).map(|s| s - 100)
                            })
                            .flatten()
                    });
                    if let Some(score) = score {
                        candidate(&mut dirs, limit, score, || path.to_owned());
                    }
                }
            }
            let parent = if !folder_search && tokens.len() > 1 {
                path.to_string_lossy().to_lowercase()
            } else {
                String::new()
            };
            let suffix = tokens.last().copied().unwrap_or("");
            let path_match = !parent.is_empty()
                && parents_match(&parent, &tokens[..tokens.len() - 1]);
            let required = if path_match {
                store::mask(suffix)
            } else {
                mask
            };
            if dir.name_mask & required != required {
                continue;
            }
            let mut visit = |page: &[u8]| -> Result<bool> {
                if cancelled() {
                    return Ok(false);
                }
                store::records(page, required, |name, bits, hidden, _| {
                    visited += 1;
                    if visited % 1024 == 0 && cancelled() {
                        return Ok(false);
                    }
                    if hidden && !show_hidden {
                        return Ok(true);
                    }
                    let mut score = None;
                    if mask & bits == mask {
                        score = rank(&q, name);
                    }
                    if path_match && score.is_none() {
                        score = rank(suffix, name).map(|s| s - 100);
                    }
                    if let Some(score) = score {
                        candidate(&mut files, limit, score, || path.join(name));
                    }
                    Ok(true)
                })
            };
            if let Some(pages) = &dir.pages {
                for page in pages.iter() {
                    if !visit(page)? {
                        break;
                    }
                }
            } else if dir.own.files != 0 {
                if unavailable { continue; }
                if db.is_none() {
                    match store::reader(&state.db) {
                        Ok(reader) => db = Some(reader),
                        Err(e) if folder_search => return Err(e),
                        Err(e) => {
                            *complete = false;
                            page_error = Some(e);
                            unavailable = true;
                            continue;
                        }
                    }
                }
                match store::checked_pages(db.as_ref().unwrap(), dir, &mut visit) {
                    Ok(true) => {}
                    Ok(false) => return Ok(Some(Vec::new())),
                    Err(e) if folder_search => return Err(e),
                    Err(e) => {
                        *complete = false;
                        page_error = Some(e);
                    }
                }
            }
        }
        if !folder_search {
            pending_names(&scope, root, state.db.parent().unwrap(), show_hidden, cancelled, |path, is_dir| {
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else { return };
                let score = rank(q, name).or_else(|| {
                    if tokens.len() < 2 { return None; }
                    let parent = path.parent()?.to_string_lossy().to_lowercase();
                    if !parents_match(&parent, &tokens[..tokens.len() - 1]) { return None; }
                    rank(tokens.last()?, name).map(|s| s - 100)
                });
                if let Some(score) = score {
                    let best = if is_dir { &mut dirs } else { &mut files };
                    if !best.iter().any(|Reverse((_, Reverse(existing)))| *existing == path) {
                        candidate(best, limit, score, || path);
                    }
                }
            });
        }
    }
    if !covered {
        return Ok(None);
    }
    let mut result = Vec::new();
    let mut allowed = HashMap::new();
    for (heap, is_dir) in [(dirs, true), (files, false)] {
        for Reverse((_, Reverse(path))) in heap.into_sorted_vec() {
            if cancelled() {
                return Ok(Some(vec![]));
            }
            let Some(parent) = path.parent() else {
                continue;
            };
            // The name index never grants authority. Recheck parent visibility
            // and all link boundaries before handing any path back to the UI.
            if !*allowed
                .entry(parent.to_owned())
                .or_insert_with(|| safe(parent) && StatisticsCursor::open(parent).is_ok())
            {
                continue;
            }
            if crate::fs::scan_policy::is_scan_excluded(&path) {
                continue;
            }
            use std::os::windows::fs::MetadataExt;
            if std::fs::symlink_metadata(&path).is_ok_and(|m| {
                m.is_dir() == is_dir
                    && !fldr_win_space::directory::skip_statistics_entry(m.file_attributes())
                    && (show_hidden || m.file_attributes() & 6 == 0)
            }) && (!is_dir || StatisticsCursor::open(&path).is_ok())
            {
                result.push((path, is_dir));
            }
        }
    }
    if state.revision.load(Ordering::Acquire) != revision || state.paused.load(Ordering::Acquire) {
        return Ok(None);
    }
    if live.iter().any(|w| !w.reader_ready()) {
        if folder_search { return Ok(None); }
        *complete = false;
    }
    if result.is_empty() {
        if let Some(error) = page_error { return Err(error); }
    }
    Ok(Some(result))
}

/// None delegates to FLDR's live search. The query runs only on a blocking worker.
pub fn search(
    base: Option<&Path>,
    q: &str,
    show_hidden: bool,
    limit: usize,
    folder_search: bool,
    cancelled: impl Fn() -> bool,
) -> Option<Vec<(PathBuf, bool)>> {
    search_checked(base, q, show_hidden, limit, folder_search, cancelled).map(|(hits, _)| hits)
}

/// Completeness belongs to the exact generation read by the query. A newer
/// generation's coverage cannot retroactively certify older results.
pub fn search_checked(
    base: Option<&Path>,
    q: &str,
    show_hidden: bool,
    limit: usize,
    folder_search: bool,
    cancelled: impl Fn() -> bool,
) -> Option<(Vec<(PathBuf, bool)>, bool)> {
    let state = GLOBAL.get()?;
    if !enabled() || cancelled() { return None; }
    request_reconciliation(state, base);
    for attempt in 0..2 {
        let generation = state.revision.load(Ordering::Acquire);
        let mut complete = true;
        let matches = find_checked(
            state, base, q, show_hidden, limit, folder_search, &cancelled, &mut complete,
        ).ok().flatten();
        if cancelled() { return None; }
        if let Some(hits) = matches { return Some((hits, complete)); }
        if attempt != 0 || generation == state.revision.load(Ordering::Acquire) { break; }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goto_salient_names_survive_a_common_query_and_ties_are_stable() {
        let mut best = Best::new();
        for name in ["report_1.txt", "report_0.txt", "myreport", "report", "report.md"] {
            candidate(&mut best, 3, rank("report", name).unwrap(), || name.into());
        }
        let got: Vec<_> = best.into_sorted_vec().into_iter().map(|Reverse((_,Reverse(p)))| p).collect();
        assert_eq!(got, ["report", "report.md", "report_0.txt"].map(PathBuf::from));
        assert!(rank("repotr", "Report.txt").is_some());
        assert!(rank("rpt", "Report.txt").is_some());
        assert!(rank("été", "ÉTÉ-日本語.txt").is_some());
        assert!(rank("é日", "ÉTÉ-日本語.txt").is_some());
        assert!(parents_match("c:/work/year/project", &["wor", "proj"]));
        assert!(!parents_match("c:/work/year/project", &["proj", "wor"]));
    }
}
