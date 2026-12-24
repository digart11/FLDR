//! One lookup per normalized extension, including negative results.
#![allow(unsafe_code)]
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, mpsc, atomic::{AtomicU64, Ordering}};
use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Shell::{SHGetFileInfoW, SHFILEINFOW, SHGFI_TYPENAME, SHGFI_USEFILEATTRIBUTES};

static LABELS: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Default::default);
pub(super) static VERSION: AtomicU64 = AtomicU64::new(0);
static REQUESTS: LazyLock<mpsc::Sender<String>> = LazyLock::new(|| {
    let (tx, rx) = mpsc::channel::<String>();
    let _ = std::thread::Builder::new().name("fldr-type-names".into()).spawn(move || unsafe {
        if CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_err() { return; }
        for ext in rx {
            let name: Vec<u16> = format!("file.{ext}").encode_utf16().chain([0]).collect();
            let mut info = SHFILEINFOW::default();
            if SHGetFileInfoW(PCWSTR(name.as_ptr()), FILE_ATTRIBUTE_NORMAL, Some(&mut info),
                std::mem::size_of::<SHFILEINFOW>() as u32, SHGFI_TYPENAME | SHGFI_USEFILEATTRIBUTES) == 0 {
                continue;
            }
            let buf = info.szTypeName;
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            let label = String::from_utf16_lossy(&buf[..end]);
            // Broken registrations sometimes expose a ProgID such as Paint.Picture.
            let prog_id = label.contains('.') && !label.contains(char::is_whitespace);
            if !label.trim().is_empty() && !prog_id && !label.eq_ignore_ascii_case("File") {
                let old = LABELS.lock().unwrap().insert(ext, label.clone());
                if old.as_ref() != Some(&label) {
                    VERSION.fetch_add(1, Ordering::Release);
                    crate::ui_wake::wake();
                }
            }
        }
        CoUninitialize();
    });
    tx
});

// FileEntry::extension already lowercases the suffix.
pub(super) fn label(ext: &str) -> String {
    let mut labels = LABELS.lock().unwrap();
    if let Some(label) = labels.get(ext) { return label.clone(); }
    let fallback = format!("{} File", ext.to_uppercase());
    labels.insert(ext.into(), fallback.clone());
    let _ = REQUESTS.send(ext.into());
    fallback
}
