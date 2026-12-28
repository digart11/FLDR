//! Regression checks for outbound filesystem drags. No system clipboard access.
use super::*;
use clipboard_formats::{cf_preferred_drop_effect, cf_shell_id_list};
use ole_clipboard::read_u32_format;
use std::fs;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use windows::core::HSTRING;
use windows::Win32::{
    Foundation::{DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, POINTL, S_OK},
    System::{
        Ole::{OleInitialize, OleUninitialize, MK_ALT},
        SystemServices::{MK_CONTROL, MK_LBUTTON, MK_RBUTTON, MK_SHIFT, MODIFIERKEYS_FLAGS},
    },
    UI::Shell::{BHID_SFUIObject, IShellItem, SHCreateItemFromParsingName},
};

struct Ole;

impl Ole {
    fn init() -> Self {
        unsafe { OleInitialize(None).unwrap() };
        Self
    }
}

impl Drop for Ole {
    fn drop(&mut self) {
        unsafe { OleUninitialize() };
    }
}

#[test]
fn ordinary_drags_are_neutral_but_clipboard_and_copy_only_sources_keep_intent() {
    let _ole = Ole::init();
    let root = tempfile::tempdir().unwrap();
    let paths = [root.path().join("A.txt"), root.path().join("B.txt")];
    for path in &paths {
        fs::write(path, b"test").unwrap();
    }
    let both = DROPEFFECT_COPY | DROPEFFECT_MOVE;
    assert_eq!(filesystem_drag_effects(), both | DROPEFFECT_LINK);
    for allowed in [
        filesystem_drag_effects(),
        both,
        DROPEFFECT_COPY,
        DROPEFFECT_MOVE,
    ] {
        let data = FldrDataObject::new(&paths, allowed, Arc::default()).unwrap();
        let explicit = allowed == DROPEFFECT_COPY || allowed == DROPEFFECT_MOVE;
        unsafe {
            assert_eq!(drop_target::read_cf_hdrop(&data), paths);
            assert!(drop_target::is_fldr_source(&data));
            assert_eq!(
                read_u32_format(&data, cf_preferred_drop_effect()),
                explicit.then_some(allowed.0)
            );
            // The first DWORD of the Shell ID list is the number of child PIDLs.
            assert_eq!(
                read_u32_format(&data, cf_shell_id_list()),
                allowed.contains(DROPEFFECT_LINK).then_some(2)
            );
        }
    }
}

#[test]
fn right_drag_waits_for_the_right_button_and_honors_cancellation() {
    let source: windows::Win32::System::Ole::IDropSource =
        FldrDropSource { right_button: true }.into();
    unsafe {
        assert_eq!(source.QueryContinueDrag(false, MK_RBUTTON), S_OK);
        assert_eq!(
            source.QueryContinueDrag(false, MODIFIERKEYS_FLAGS(0)),
            DRAGDROP_S_DROP
        );
        assert_eq!(
            source.QueryContinueDrag(true, MK_RBUTTON),
            DRAGDROP_S_CANCEL
        );
        assert_eq!(
            source.QueryContinueDrag(false, MK_RBUTTON | MK_LBUTTON),
            DRAGDROP_S_CANCEL
        );
    }
}

#[test]
fn non_moves_cannot_authorize_drag_source_cleanup() {
    for right in [false, true] {
        for effect in [DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_NONE] {
            assert_ne!(
                completed_drag_effect(DRAGDROP_S_DROP, effect, DROPEFFECT_MOVE.0, None, right),
                DROPEFFECT_MOVE
            );
            assert!(!source_should_remove(
                DROPEFFECT_MOVE.0,
                Some(effect.0),
                right
            ));
        }
        assert_eq!(
            completed_drag_effect(
                DRAGDROP_S_CANCEL,
                DROPEFFECT_MOVE,
                DROPEFFECT_MOVE.0,
                None,
                right
            ),
            DROPEFFECT_NONE
        );
    }
}

// Exercise the real folder target without moving the user's mouse. An installed
// handler can take ownership and return NONE before publishing the destination.
fn drop_into(paths: &[PathBuf], dest: &Path, keys: MODIFIERKEYS_FLAGS, expected: DROPEFFECT) {
    let allowed = filesystem_drag_effects();
    let performed = Arc::new(AtomicU32::new(EFFECT_NOT_REPORTED));
    let data = FldrDataObject::new(paths, allowed, performed.clone()).unwrap();
    unsafe {
        let item: IShellItem =
            SHCreateItemFromParsingName(&HSTRING::from(dest.as_os_str()), None).unwrap();
        let target: IDropTarget = item.BindToHandler(None, &BHID_SFUIObject).unwrap();
        let point = POINTL::default();
        let mut effect = allowed;
        target
            .DragEnter(&data, MK_LBUTTON | keys, point, &mut effect)
            .unwrap();
        effect = allowed;
        target
            .DragOver(MK_LBUTTON | keys, point, &mut effect)
            .unwrap();
        if effect != expected {
            target.DragLeave().unwrap();
            panic!("unexpected effect {effect:?}, expected {expected:?}");
        }
        effect = allowed;
        target.Drop(&data, keys, point, &mut effect).unwrap();
        let logical = read_u32_format(&data, clipboard_formats::cf_logical_performed_drop_effect());
        let cleanup = completed_drag_effect(
            DRAGDROP_S_DROP,
            effect,
            performed.load(Ordering::Relaxed),
            logical,
            false,
        );
        if expected != DROPEFFECT_MOVE {
            assert_ne!(cleanup, DROPEFFECT_MOVE);
        }
    }
}

#[test]
#[ignore = "requires FILEOP_TEST_SECOND_VOLUME_TEMP and performs real Windows Shell drops"]
fn outbound_filesystem_drop_matrix() {
    let _ole = Ole::init();
    let other = PathBuf::from(std::env::var_os("FILEOP_TEST_SECOND_VOLUME_TEMP").unwrap());
    for cross in [false, true] {
        let default = if cross {
            DROPEFFECT_COPY
        } else {
            DROPEFFECT_MOVE
        };
        for (folder, keys, expected) in [
            (true, MODIFIERKEYS_FLAGS(0), default),
            (true, MK_CONTROL, DROPEFFECT_COPY),
            (true, MK_SHIFT, DROPEFFECT_MOVE),
            (true, MODIFIERKEYS_FLAGS(MK_ALT), DROPEFFECT_LINK),
            (false, MODIFIERKEYS_FLAGS(0), default),
            (false, MK_CONTROL, DROPEFFECT_COPY),
            (false, MK_SHIFT, DROPEFFECT_MOVE),
            (false, MODIFIERKEYS_FLAGS(MK_ALT), DROPEFFECT_LINK),
        ] {
            let src = tempfile::tempdir().unwrap();
            let dst = if cross {
                tempfile::tempdir_in(&other)
            } else {
                tempfile::tempdir()
            }
            .unwrap();
            let drive = |p: &Path| {
                p.canonicalize()
                    .unwrap()
                    .components()
                    .next()
                    .unwrap()
                    .as_os_str()
                    .to_ascii_lowercase()
            };
            assert_eq!(drive(src.path()) != drive(dst.path()), cross);
            let count = if folder && keys.0 == 0 { 4096 } else { 3 };
            let payload = |i: usize| i.to_le_bytes().repeat(2048);
            let tree = src.path().join("Album");
            if folder {
                fs::create_dir_all(tree.join("empty")).unwrap();
            }
            let base = if folder { tree.as_path() } else { src.path() };
            let files: Vec<_> = (0..count)
                .map(|i| base.join(format!("item-{i}.bin")))
                .collect();
            for (i, path) in files.iter().enumerate() {
                fs::write(path, payload(i)).unwrap();
            }
            let selection = if folder {
                std::slice::from_ref(&tree)
            } else {
                &files
            };
            println!(
                "cross={cross} folder={folder} keys={keys:?} expected={expected:?} files={count}"
            );
            drop_into(selection, dst.path(), keys, expected);
            let link = expected == DROPEFFECT_LINK;
            let output = if folder && !link {
                dst.path().join("Album")
            } else {
                dst.path().to_owned()
            };
            let moved = expected == DROPEFFECT_MOVE;
            let deadline = Instant::now() + Duration::from_secs(45);
            let entries = if link {
                selection.len()
            } else {
                count + usize::from(folder)
            };
            while fs::read_dir(&output).map(|it| it.count()).unwrap_or(0) != entries
                || (moved && selection.iter().any(|p| p.exists()))
            {
                assert!(Instant::now() < deadline, "incomplete drop");
                std::thread::sleep(Duration::from_millis(50));
            }
            assert_eq!(fs::read_dir(dst.path()).unwrap().count(), selection.len());
            assert_eq!(
                fs::read_dir(src.path()).unwrap().count(),
                if moved { 0 } else { selection.len() }
            );
            if folder {
                assert_eq!(tree.join("empty").is_dir(), !moved);
                if !link {
                    assert!(output.join("empty").is_dir());
                }
            }
            if link {
                let mut targets = Vec::new();
                for entry in fs::read_dir(&output).unwrap() {
                    let path = entry.unwrap().path();
                    assert_eq!(path.extension().unwrap(), "lnk");
                    let target = fldr_win_space::metadata::shortcut_target(&path).unwrap();
                    targets.push(fs::canonicalize(target).unwrap());
                }
                assert!(selection
                    .iter()
                    .all(|p| targets.contains(&p.canonicalize().unwrap())));
            }
            for (i, source) in files.iter().enumerate() {
                if !moved {
                    assert_eq!(fs::read(source).unwrap(), payload(i));
                }
                if !link {
                    let target = output.join(source.file_name().unwrap());
                    assert_eq!(fs::read(target).unwrap(), payload(i));
                }
            }
        }
    }
}
