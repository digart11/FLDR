//! Opt-in drop target for file managers and browser downloads. The shortcut
//! only supplies a fixed switch. Windows appends the dropped filesystem path.
use std::{io, path::Path};
use windows::core::{w, Interface, HSTRING};
use windows::Win32::{
    System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistStream, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED, STGC_DEFAULT, STGM_FAILIFTHERE, STGM_SHARE_EXCLUSIVE, STGM_WRITE,
    },
    UI::Shell::{IShellLinkW, SHCreateStreamOnFileEx, ShellLink},
};

/// Runs before GUI startup and association repair. No user directories or
/// registrations are touched. A link from an older candidate is never replaced.
pub fn create_reveal_shortcut() -> io::Result<std::path::PathBuf> {
    let exe = std::env::current_exe()?;
    let link = exe.with_file_name("Show in FLDR.lnk");
    save(&exe, &link).map_err(io::Error::other)?;
    Ok(link)
}

fn save(exe: &Path, destination: &Path) -> windows::core::Result<()> {
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { CoUninitialize() }
        }
    }
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let _apartment = Apartment;
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(exe.as_os_str()))?;
        link.SetArguments(w!("--select"))?;
        if let Some(dir) = exe.parent() {
            link.SetWorkingDirectory(&HSTRING::from(dir.as_os_str()))?;
        }
        let persist: IPersistStream = link.cast()?;
        // STGM_FAILIFTHERE with fCreate=TRUE is an atomic create-new.
        let stream = SHCreateStreamOnFileEx(
            &HSTRING::from(destination.as_os_str()),
            (STGM_WRITE | STGM_SHARE_EXCLUSIVE | STGM_FAILIFTHERE).0,
            0,
            true,
            None,
        )?;
        persist.Save(&stream, true)?;
        stream.Commit(STGC_DEFAULT)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn unicode_reveal_link_never_replaces_an_existing_link() {
        let folder = std::env::temp_dir().join(format!("FLDR-Łódź-{}", std::process::id()));
        std::fs::create_dir(&folder).unwrap();
        let destination = folder.join("Show in FLDR.lnk");
        let exe = folder.join("FLDR.exe");
        std::fs::write(&exe, []).unwrap();
        super::save(&exe, &destination).unwrap();
        let original = std::fs::read(&destination).unwrap();
        assert!(!original.is_empty());
        assert!(super::save(&exe, &destination).is_err());
        assert_eq!(std::fs::read(&destination).unwrap(), original);
        assert_eq!(
            crate::metadata::shortcut_target(&destination).as_deref(),
            exe.to_str()
        );
        std::fs::remove_file(destination).unwrap();
        std::fs::remove_file(exe).unwrap();
        std::fs::remove_dir(folder).unwrap();
    }
}
