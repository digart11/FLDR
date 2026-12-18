# FLDR 1.4.0 RC2 validation

Development build on `dev/1.4.0-rc2` from RC1 `46acf93`. The archived executable matched its recorded SHA-256 `F4130ACF986FC3FB0E56B65E4729F089D56AD1647E58823D192D5A9497C1201D`. The development build keeps the repository's existing package version metadata.

## Reliability findings

The reported temporary drive-root content, unexpected found.* folders, Documents and Downloads, empty local drives and incorrect drive icons were **not reproduced**. No common cause has been established.

| Failure path | Change and coverage |
| --- | --- |
| Splitting copied a loaded runtime wholesale. When a virtual or remote source fell back to Home this could put the previous rows under a new path. A copied local listing also had no independent watcher. | Share only a loaded, matching directory array with matching sort, provider and visibility. Give the new pane fresh selection, filters and operation identity, and start its own watcher. Otherwise load its destination normally. The native split test initially reproduced inherited category state. The mismatched location case is covered separately by a regression test. |
| A previous request ID survived navigation if dispatch returned early, for example on disconnected FTP. An empty completed listing also accepted a late preview. | Clear the operation before provider dispatch. Match tab, operation and recorded local, server or remote location. Only loading panes accept previews. Model tests exercise repeated changes of authority and overlapping requests. |
| A quick-search worker could return indices for a replaced or reordered array. Installing them stamped those indices with the new version. | Check the captured entry version and visibility flags. Recompute against current entries for a still-current query if its projection changed. |
| A disconnected network session could return before retiring another connection's rows. | Remove the old network listing before resolving the new session. Keep the existing connection epoch, operation and location checks. |
| Tree child results had no operation or source location guard. Watcher deltas could insert descendants into an immediate listing. | Match child requests by pane, path, operation and origin. Only apply direct children to directory rows, treating cross-parent renames as one-sided changes. Preserve recursive events for Space Lens. |

Local and UNC paths use the directory provider. SMB server share requests coalesce by lowercase server name with separate tab and operation tokens. Native network connections have their own session state. No shared directory content cache was found on the local listing path. Drive snapshots refresh on a worker, with mapped drive probes matched by mount point and label. Icon fallback uses the drive flags. No change was made to drive discovery or icon selection. A stalled network call can still occupy a worker. Saturation and physical disconnection were not tested.

For a recurrence, start FLDR with `FLDR_NAV_TRACE=1`. The existing `%TEMP%\FLDR-Navigation-Trace.log` records request, preview and completion timings. The added `stale_listing` event records the rejected pane and operation IDs without logging file names. Remove the variable to disable tracing.

## Automated checks on Windows

- `cargo test --offline --locked -p atlas-model --lib` passed 182 tests, including category counts, hidden and system separation, stale summary rejection, navigation, selection and all five view index spaces.
- The filesystem subset passed 133 tests with 3 ignored when run serially. In the first parallel run, `paired_workers_and_cloud_save_preserve_all_siblings` returned Cancelled instead of Exact(1). It passed five additional isolated runs. This remains an unresolved intermittent test failure. Listing, cancellation, real filesystem watcher and overlapping local request tests passed. The unavailable UNC completion was simulated with a delayed timeout.
- `cargo test --offline --locked -p atlas-ui --lib -- --test-threads=3` passed 430 tests with 10 ignored using `RUST_MIN_STACK=67108864`. The initial default-stack run aborted in the Windows shell drop description test. The stack override applies to tests only.
- `cargo build --offline --locked` produced the default-feature debug executable. Existing compiler warnings remain.

### Native GPU lab

The final run returned `Ok(())` and saved eight frames. It exercised Details, Grid, List, Tree and Miller, seven built-in themes, window widths from 820 to 1,280 logical pixels, and side-by-side panes approximately 510 pixels wide. It checked category filtering, clearing, hidden visibility, independent split state, live create, rename and move-out changes in both panes, then opened another tab and rapidly alternated between a mixed and empty directory. The last tab finished loaded and empty. The lab invokes the same handlers as the controls. Pointer hit testing and wheel scrolling were not automated.

To repeat, use a fresh dedicated output folder and an isolated configuration folder. The lab writes its own fixtures and screenshots.

```powershell
$env:ATLAS_PREVIEW_LAB = Join-Path $env:TEMP ([guid]::NewGuid().ToString())
$env:FLDR_CONFIG_DIR = Join-Path $env:ATLAS_PREVIEW_LAB 'config'
$env:FLDR_HEADER_LAB = '1'
cargo run --locked --features ui-lab --bin FLDR
Get-Content (Join-Path $env:ATLAS_PREVIEW_LAB 'header-result.txt')
```

## Measurements

Eight warm debug iterations of `fs::list::rc_listing_benchmark` enumerated the Cargo dependency output directory with name sorting. RC1 was measured before changing the listing code. RC2 used `FLDR_BENCH_HEADER=1`. Build outputs changed the row count slightly. Values are medians. The harness deliberately waits for the complete summary to measure its CPU cost.

| Measurement | RC1, 6,402 rows | RC2 enabled, 6,459 rows |
| --- | ---: | ---: |
| Enumeration, sort and model install | 32.22 ms | 33.55 ms |
| Start to first visible indices including summary | 32.54 ms | 38.07 ms |
| Quick filter “rs” | 4.96 ms | 4.98 ms |
| Category filter “Other” | unavailable | 4.28 ms |
| 1,000 cached projection reads | 11.6 µs | 20.3 µs |

Based on this measurement, the app requests the summary on a worker at 4,096 items and above. The rows can render while that work completes. The benchmark excludes GPU painting and does not measure the final asynchronous time to first paint. Category filtering is synchronous. The header reuses the directory enumeration and performs no recursive size query. Enabling it refreshes loaded directory listings to obtain hidden entries. Hidden entries can increase memory and portable fallback metadata work. No per-file system call trace was collected.

### Isolated application smoke runs

Each run used a temporary configuration, the Copper Haze Glass theme, the same local directory with ten visible children and one dot file, and navigation tracing. A hidden test window ran for nine seconds before a six-second idle sample. All processes remained responsive.

| Single sample | RC1 archive | RC2 debug off | RC2 debug on |
| --- | ---: | ---: | ---: |
| Listing request to application | 36 ms | 47 ms | 55 ms |
| Worker queue to completed listing | 1 ms | 1 ms | 1 ms |
| Working set | 116.7 MiB | 259.7 MiB | 259.8 MiB |
| CPU time in six seconds | 15.625 ms | 0 ms | 31.25 ms |
| Process read / write operations during idle | 0 / 0 | 0 / 0 | 0 / 0 |
| Other process I/O operations during idle | 89 | 84 | 84 |

The archived build and debug build have different compilation profiles. The small sample, overlapping compilation and scheduler granularity preclude a performance improvement claim. Windows process I/O counters include non-filesystem operations. The enabled run queued eleven items and installed ten visible rows.

## Scope

The header uses the current directory root in Tree and Miller views. It is suppressed for recursive results, branch views, archives, tags, This PC and server share lists. Counts include eligible hidden items even when their rows are hidden. Native FTP and SFTP listings use dot names for hidden items and preserve the provider's original visibility by default. Provider-host entries that supply no hidden metadata cannot report hidden counts. The size is omitted unless the existing cache reports an exact value. No calculator or polling task was added.

Live authenticated SMB, FTP, FTPS, SFTP and cloud sessions, mapped drive outages, manual and automatic statistics on real shares, and long-duration CPU and memory behavior still need field verification.
