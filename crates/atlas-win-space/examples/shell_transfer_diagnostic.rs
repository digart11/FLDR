//! Disposable runtime cases for the opt-in Shell transfer experiment.
#[cfg(windows)]
mod diagnostic {
    use atlas_win_space::shell_transfer_lab::{start, Outcome, TransferKind, TransferRequest};
    use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt};
    use std::{
        error::Error,
        fs,
        io::{self, Read, Write},
        path::{Path, PathBuf},
        thread,
        time::{Duration, Instant},
    };
    use windows::Win32::Foundation::HANDLE;
    use windows::{
        core::PCWSTR,
        Win32::{
            Foundation::{GetLastError, WAIT_OBJECT_0, WAIT_TIMEOUT},
            Storage::FileSystem::{
                FindCloseChangeNotification, FindFirstChangeNotificationW,
                FindNextChangeNotification, FILE_NOTIFY_CHANGE_DIR_NAME,
                FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
            },
            System::{Com::CoCreateGuid, Threading::WaitForSingleObject},
        },
    };

    struct Watch(HANDLE);
    impl Watch {
        fn new(path: &Path) -> windows::core::Result<Self> {
            let wide: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            unsafe {
                FindFirstChangeNotificationW(
                    PCWSTR(wide.as_ptr()),
                    true,
                    FILE_NOTIFY_CHANGE_FILE_NAME
                        | FILE_NOTIFY_CHANGE_DIR_NAME
                        | FILE_NOTIFY_CHANGE_LAST_WRITE,
                )
                .map(Self)
            }
        }

        fn signaled(&self) -> windows::core::Result<bool> {
            match unsafe { WaitForSingleObject(self.0, 0) } {
                WAIT_OBJECT_0 => {
                    unsafe { FindNextChangeNotification(self.0)? };
                    Ok(true)
                }
                WAIT_TIMEOUT => Ok(false),
                _ => Err(windows::core::Error::from_hresult(
                    windows::core::HRESULT::from_win32(unsafe { GetLastError().0 }),
                )),
            }
        }
    }
    impl Drop for Watch {
        fn drop(&mut self) {
            let _ = unsafe { FindCloseChangeNotification(self.0) };
        }
    }

    fn fresh(base: &Path) -> Result<PathBuf, Box<dyn Error>> {
        let id = unsafe { CoCreateGuid()? };
        let path = base.join(format!("FLDR-shell-transfer-{id:?}"));
        fs::create_dir(&path)?;
        Ok(path)
    }

    fn same_bytes(file: &Path, expected_len: usize, fill: u8) -> io::Result<bool> {
        let input = fs::File::open(file)?;
        let length = input.metadata()?.len();
        if length != expected_len as u64 {
            return Ok(false);
        }
        let mut buffer = vec![0; 64 * 1024];
        let mut reader = io::BufReader::new(input);
        loop {
            let count = reader.read(&mut buffer)?;
            if count == 0 {
                return Ok(true);
            }
            if buffer[..count].iter().any(|&byte| byte != fill) {
                return Ok(false);
            }
        }
    }

    fn pattern(path: &Path, size: usize, byte: u8) -> io::Result<()> {
        let mut output = fs::File::create_new(path)?;
        let block = vec![byte; 64 * 1024];
        let mut remaining = size;
        while remaining != 0 {
            let amount = remaining.min(block.len());
            output.write_all(&block[..amount])?;
            remaining -= amount;
        }
        Ok(())
    }

    fn run_case(case: &str, secondary: Option<&Path>) -> Result<(), Box<dyn Error>> {
        let sandbox = fresh(&std::env::temp_dir())?;
        let source_dir = sandbox.join("from");
        let destination = match secondary {
            Some(base) => fresh(base)?,
            None => sandbox.join("to"),
        };
        fs::create_dir(&source_dir)?;
        if secondary.is_none() {
            fs::create_dir(&destination)?;
        }
        let source = source_dir.join("sample.bin");
        let folder = source_dir.join("tree");
        let case_size = if case == "large" {
            64 * 1024 * 1024
        } else {
            17
        };
        let multi = case == "batch";
        let kind = if ["move", "cross-move"].contains(&case) {
            TransferKind::Move
        } else {
            TransferKind::Copy
        };
        pattern(&source, case_size, 0x5A)?;
        let mut sources = vec![source.clone()];
        if multi {
            fs::create_dir_all(folder.join("empty"))?;
            pattern(&folder.join("nested.bin"), 23, 0x7B)?;
            pattern(&source_dir.join("extra.bin"), 29, 0x7C)?;
            sources.extend([folder, source_dir.join("extra.bin")]);
        }
        if matches!(case, "conflict" | "partial") {
            pattern(&destination.join("sample.bin"), 10, 0x29)?;
        }
        if case == "unsupported" {
            sources.push(source.clone());
        }
        if case == "partial" {
            let free_name = source_dir.join("no-conflict.bin");
            pattern(&free_name, 37, 0x3C)?;
            sources.push(free_name);
        }
        // Retain an exclusive handle for the manual sharing-violation case.
        let _locked = if case == "locked" {
            Some(
                fs::OpenOptions::new()
                    .read(true)
                    .share_mode(0)
                    .open(&source)?,
            )
        } else {
            None
        };
        let watcher = Watch::new(&destination)?;
        if case == "unsupported" {
            pattern(&destination.join("unrelated-notification.bin"), 3, 0x31)?;
        }
        let begin = Instant::now();
        let job = start(TransferRequest {
            sources,
            destination: destination.clone(),
            kind,
            callback_timeout: Duration::from_secs(8),
        })?;
        println!("case={case} workspace={}", sandbox.display());
        println!("destination={}", destination.display());
        let mut notifications = 0;
        let mut observation = false;
        let mut idle_polls = 0;
        let report = loop {
            let now = watcher.signaled()?;
            notifications += u32::from(now);
            if let Some(report) = job.try_report()? {
                break report;
            }
            observation |= now;
            idle_polls += 1;
            if begin.elapsed() > Duration::from_secs(60) {
                return Err("diagnostic timed out after dispatch might have begun; do not retry this fixture".into());
            }
            thread::sleep(Duration::from_millis(15));
        };
        println!("report={report:?}");
        println!("directory_hints={notifications} hint_before_report={observation} idle_polls={idle_polls}");
        if case == "unsupported" {
            if !matches!(report.outcome, Outcome::NotDispatched(_))
                || !source.exists()
                || destination.join("sample.bin").exists()
            {
                return Err("invalid duplicate selection should stop before Drop".into());
            }
            return Ok(());
        }
        if matches!(case, "conflict" | "partial" | "locked") {
            println!("existing and published files (inspect after resolving the Shell dialog)");
            for entry in fs::read_dir(&destination)? {
                println!("{}", entry?.path().display());
            }
            return Ok(());
        }
        // The fixture supplies independent ground truth. The route itself does
        // not promote filesystem notifications or these reads to a result.
        let output = destination.join("sample.bin");
        let verify_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < verify_deadline
            && (!same_bytes(&output, case_size, 0x5A).unwrap_or(false)
                || source.exists() != (kind == TransferKind::Copy))
        {
            thread::sleep(Duration::from_millis(25));
        }
        if !same_bytes(&output, case_size, 0x5A)? || source.exists() != (kind == TransferKind::Copy)
        {
            return Err(
                "fixture bytes or source disposition differed from the requested transfer".into(),
            );
        }
        if multi
            && (!same_bytes(&destination.join("tree/nested.bin"), 23, 0x7B)?
                || !same_bytes(&destination.join("extra.bin"), 29, 0x7C)?
                || !destination.join("tree/empty").is_dir())
        {
            return Err("multi-source fixture verification failed".into());
        }
        println!(
            "verified_fixture_bytes=true source_present={}",
            source.exists()
        );
        Ok(())
    }

    pub fn run() -> Result<(), Box<dyn Error>> {
        let mut args = std::env::args_os().skip(1);
        let chosen = args.next().unwrap_or_else(|| "suite".into());
        let case = chosen.to_str().ok_or("non-Unicode case name")?;
        let secondary = args.next().map(PathBuf::from);
        if args.next().is_some() {
            return Err("too many arguments".into());
        }
        match (case, secondary.as_deref()) {
            ("suite", None) => {
                for case in ["copy", "move", "batch", "large", "unsupported"] { run_case(case, None)?; }
                Ok(())
            }
            ("copy" | "move" | "batch" | "large" | "unsupported" | "conflict" | "partial" | "locked", None) => run_case(case, None),
            ("cross-move", Some(root)) => run_case(case, Some(root)),
            _ => Err("usage: shell_transfer_diagnostic [suite|copy|move|batch|large|unsupported|conflict|partial|locked|cross-move DIRECTORY]".into()),
        }
    }
}

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    diagnostic::run()
}

#[cfg(not(windows))]
fn main() {
    eprintln!("Windows is required for this diagnostic.");
}
