//! Actual COM entry points, without touching the session clipboard.
use super::*;
use std::cell::Cell;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr::null_mut;
use std::rc::Rc;
use windows::core::{IUnknown, IUnknown_Vtbl, Interface, GUID};
use windows::Win32::Foundation::{E_NOINTERFACE, S_OK};
use windows::Win32::System::Com::IAgileObject;
use windows::Win32::System::Ole::{OleInitialize, OleUninitialize, DROPEFFECT_COPY};

fn object() -> IDataObject {
    FldrDataObject::new(
        &[PathBuf::from(r"C:\fixture.txt")],
        DROPEFFECT_COPY,
        Arc::default(),
    )
    .unwrap()
}

fn format(id: u16) -> FORMATETC {
    FORMATETC {
        cfFormat: id,
        ptd: null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    }
}

fn private_id() -> u16 {
    unsafe {
        windows::Win32::System::DataExchange::RegisterClipboardFormatW(windows::core::w!(
            "FLDR.CallbackTest"
        )) as u16
    }
}

fn read_value(object: &IDataObject, id: u16) -> Option<u32> {
    unsafe {
        let mut result = object.GetData(&format(id)).ok()?;
        let data = GlobalLock(result.u.hGlobal).cast::<u32>();
        let value = if data.is_null() {
            None
        } else {
            let value = data.read_unaligned();
            let _ = GlobalUnlock(result.u.hGlobal);
            Some(value)
        };
        ReleaseStgMedium(&mut result);
        value
    }
}

fn put(object: &IDataObject, id: u16, value: u32, transfer: bool) -> Result<()> {
    unsafe {
        let mut data = STGMEDIUM::default();
        data.tymed = TYMED_HGLOBAL.0 as u32;
        data.u.hGlobal = HGLOBAL(build_u32_hglobal(value) as *mut _);
        let result = object.SetData(&format(id), &data, transfer);
        if !transfer || result.is_err() {
            ReleaseStgMedium(&mut data);
        }
        result
    }
}

// A legal STA pUnkForRelease. COM AddRef/Release may synchronously call
// back into the data object. Each callback is taken before invoking it.
#[repr(C)]
struct Owner {
    vtable: &'static IUnknown_Vtbl,
    global: HGLOBAL,
    add: Cell<Option<Box<dyn FnOnce()>>>,
    release: Cell<Option<Box<dyn FnOnce()>>>,
}

impl Drop for Owner {
    fn drop(&mut self) {
        unsafe {
            let _ = GlobalFree(Some(self.global));
        }
    }
}

impl Owner {
    const VTABLE: IUnknown_Vtbl = IUnknown_Vtbl {
        QueryInterface: Self::query,
        AddRef: Self::retain,
        Release: Self::release,
    };

    unsafe extern "system" fn query(
        this: *mut c_void,
        id: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT {
        if id.is_null() || out.is_null() {
            return E_POINTER;
        }
        *out = null_mut();
        if *id != IUnknown::IID {
            return E_NOINTERFACE;
        }
        Self::retain(this);
        *out = this;
        S_OK
    }

    unsafe extern "system" fn retain(this: *mut c_void) -> u32 {
        let p = this.cast::<Self>();
        Rc::increment_strong_count(p);
        let owner = ManuallyDrop::new(Rc::from_raw(p));
        if let Some(callback) = owner.add.take() {
            callback();
        }
        Rc::strong_count(&owner) as u32
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        let owner = Rc::from_raw(this.cast::<Self>());
        if let Some(callback) = owner.release.take() {
            callback();
        }
        (Rc::strong_count(&owner) - 1) as u32
    }

    fn new() -> Rc<Self> {
        Rc::new(Self {
            vtable: &Self::VTABLE,
            global: HGLOBAL(unsafe { build_u32_hglobal(42) } as *mut _),
            add: Cell::default(),
            release: Cell::default(),
        })
    }

    fn install(self: &Rc<Self>, object: &IDataObject, id: u16) {
        unsafe {
            let raw = Rc::into_raw(self.clone()).cast_mut().cast();
            let mut data = STGMEDIUM::default();
            data.tymed = TYMED_HGLOBAL.0 as u32;
            data.u.hGlobal = self.global;
            data.pUnkForRelease = ManuallyDrop::new(Some(IUnknown::from_raw(raw)));
            let result = object.SetData(&format(id), &data, false);
            ReleaseStgMedium(&mut data);
            result.unwrap();
        }
    }
}

#[test]
fn get_data_during_set_data_and_release() {
    let obj = object();
    let id = private_id();
    put(&obj, id, 9, false).unwrap();
    let owner = Owner::new();
    let during_copy = Rc::new(Cell::new(None));
    let (data, observed) = (obj.clone(), during_copy.clone());
    owner
        .add
        .set(Some(Box::new(move || observed.set(read_value(&data, id)))));
    owner.install(&obj, id);
    assert_eq!(during_copy.get(), Some(9));
    let during_drop = Rc::new(Cell::new(None));
    let (data, observed) = (obj.clone(), during_drop.clone());
    owner
        .release
        .set(Some(Box::new(move || observed.set(read_value(&data, id)))));
    put(&obj, id, 17, true).unwrap();
    assert_eq!(during_drop.get(), Some(17));
    assert_eq!(Rc::strong_count(&owner), 1);
}

#[test]
fn set_data_during_get_data_keeps_both_generations_alive() {
    let obj = object();
    let id = private_id();
    let owner = Owner::new();
    owner.install(&obj, id);
    let updated = Rc::new(Cell::new(false));
    let (data, observed) = (obj.clone(), updated.clone());
    owner.add.set(Some(Box::new(move || {
        observed.set(put(&data, id, 88, false).is_ok())
    })));
    assert_eq!(read_value(&obj, id), Some(42));
    assert!(updated.get());
    assert_eq!(read_value(&obj, id), Some(88));
    assert_eq!(Rc::strong_count(&owner), 1);
}

#[test]
fn overlapping_borrows_return_hresult_without_mutation() {
    let obj = object();
    let id = private_id();
    put(&obj, id, 7, false).unwrap();
    let server = obj.cast_object_ref::<FldrDataObject>().unwrap();
    let write = server.dynamic.borrow_mut();
    unsafe {
        assert_eq!(obj.GetData(&format(id)).err().unwrap().code(), E_UNEXPECTED);
        assert_eq!(obj.QueryGetData(&format(id)), E_UNEXPECTED);
        assert_eq!(
            obj.EnumFormatEtc(DATADIR_GET.0 as u32)
                .err()
                .unwrap()
                .code(),
            E_UNEXPECTED
        );
    }
    drop(write);
    let read = server.dynamic.borrow();
    assert_eq!(put(&obj, id, 8, true).unwrap_err().code(), E_UNEXPECTED);
    drop(read);
    assert_eq!(read_value(&obj, id), Some(7));
    put(&obj, id, 9, true).unwrap();
    assert_eq!(read_value(&obj, id), Some(9));
}

#[test]
fn capacity_rechecked_after_nested_format_insert() {
    let obj = object();
    let id = private_id();
    for index in 0..63 {
        put(&obj, 0x300 + index, index.into(), false).unwrap();
    }
    put(&obj, 0x300, 8, true).unwrap();
    let owner = Owner::new();
    let data = obj.clone();
    owner.add.set(Some(Box::new(move || {
        let _ = put(&data, 0x380, 12, false);
    })));
    unsafe {
        let mut medium = STGMEDIUM::default();
        medium.tymed = TYMED_HGLOBAL.0 as u32;
        medium.u.hGlobal = owner.global;
        let raw = Rc::into_raw(owner.clone()).cast_mut().cast();
        medium.pUnkForRelease = ManuallyDrop::new(Some(IUnknown::from_raw(raw)));
        let result = obj.SetData(&format(id), &medium, true);
        if result.is_err() {
            ReleaseStgMedium(&mut medium);
        }
        assert_eq!(result.unwrap_err().code(), E_OUTOFMEMORY);
    }
    assert_eq!(read_value(&obj, 0x380), Some(12));
    assert_eq!(read_value(&obj, 0x300), Some(8));
    assert_eq!(Rc::strong_count(&owner), 1);
}

fn apartment_bound(obj: &impl Interface) -> bool {
    const I_MARSHAL: GUID = GUID::from_u128(0x00000003_0000_0000_c000_000000000046);
    let mut out = null_mut();
    let result = unsafe { obj.query(&I_MARSHAL, &mut out) };
    if !out.is_null() {
        unsafe {
            drop(IUnknown::from_raw(out));
        }
    }
    obj.cast::<IAgileObject>().is_err() && result == E_NOINTERFACE
}

#[test]
fn data_and_enumerator_are_apartment_bound() {
    let obj = object();
    assert!(apartment_bound(&obj));
    let formats = unsafe { obj.EnumFormatEtc(DATADIR_GET.0 as u32).unwrap() };
    let cloned = unsafe { formats.Clone().unwrap() };
    for snapshot in [formats, cloned] {
        assert!(apartment_bound(&snapshot));
    }
}

#[test]
fn concurrent_marshaled_reads_and_writes_retain_the_last_value() -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CoWaitForMultipleHandles,
        IGlobalInterfaceTable, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, COWAIT_DEFAULT,
    };

    fn table() -> Result<IGlobalInterfaceTable> {
        const GIT: GUID = GUID::from_u128(0x00000323_0000_0000_c000_000000000046);
        unsafe { CoCreateInstance(&GIT, None, CLSCTX_INPROC_SERVER) }
    }
    unsafe {
        OleInitialize(None)?;
    }
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe {
                OleUninitialize();
            }
        }
    }
    let _sta = Apartment;
    let data = object();
    let id = private_id();
    put(&data, id, 0, false)?;
    let git = table()?;
    let cookie = unsafe { git.RegisterInterfaceInGlobal(&data, &IDataObject::IID)? };
    let mut workers = Vec::new();
    for n in 0..4 {
        workers.push(std::thread::spawn(move || -> Result<()> {
            unsafe {
                CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            }
            struct Worker;
            impl Drop for Worker {
                fn drop(&mut self) {
                    unsafe {
                        CoUninitialize();
                    }
                }
            }
            let _mta = Worker;
            let mut raw = null_mut();
            unsafe {
                table()?.GetInterfaceFromGlobal(cookie, &IDataObject::IID, &mut raw)?;
            }
            if raw.is_null() {
                return Err(E_UNEXPECTED.into());
            }
            let proxy = unsafe { IDataObject::from_raw(raw) };
            for i in 1..=32 {
                if n % 2 == 0 {
                    put(&proxy, id, i, false)?;
                }
                assert!(matches!(read_value(&proxy, id), Some(0..=32)));
                unsafe {
                    let request = format(CF_HDROP.0);
                    proxy.QueryGetData(&request).ok()?;
                    let mut files = proxy.GetData(&request)?;
                    ReleaseStgMedium(&mut files);
                    let formats = proxy.EnumFormatEtc(DATADIR_GET.0 as u32)?;
                    let mut item = [FORMATETC::default()];
                    let mut count = 0;
                    formats.Next(&mut item, Some(&mut count)).ok()?;
                    assert_eq!(count, 1);
                }
            }
            Ok(())
        }));
    }
    // Joining without dispatching COM calls here would block the owning STA.
    for worker in workers {
        let handle = HANDLE(worker.as_raw_handle());
        unsafe {
            CoWaitForMultipleHandles(COWAIT_DEFAULT.0 as u32, 15000, &[handle])?;
        }
        worker.join().unwrap()?;
    }
    unsafe {
        git.RevokeInterfaceFromGlobal(cookie)?;
    }
    assert_eq!(read_value(&data, id), Some(32));
    Ok(())
}

// Exercise the same formats as a file paste without publishing a system
// clipboard. A consumer may retain the data after the publisher shuts down.
#[test]
fn repeated_copy_cut_and_retained_consumers_have_independent_media() -> Result<()> {
    use windows::Win32::System::Ole::DROPEFFECT_MOVE;
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
    let paths = Arc::new(vec![
        PathBuf::from(r"C:\test downloads\Łódź żółć.txt"),
        PathBuf::from(r"C:\test downloads\写真, 2.png"),
    ]);
    for effect in [DROPEFFECT_COPY, DROPEFFECT_MOVE] {
        let (tx, rx) = flume::unbounded();
        let performed = Arc::<AtomicU32>::default();
        let published = FldrDataObject::with_extras(
            paths.clone(),
            effect,
            performed.clone(),
            None,
            Some((tx, Arc::new(AtomicU32::new(17)))),
        )
        .unwrap();
        let reader = published.clone();
        let replacement = object();
        drop(published);
        for attempt in 0..32 {
            assert_eq!(
                read_value(&reader, cf_preferred_drop_effect()),
                Some(effect.0)
            );
            unsafe {
                let request = format(CF_HDROP.0);
                let mut first = reader.GetData(&request)?;
                let mut second = reader.GetData(&request)?;
                assert_ne!(first.u.hGlobal, second.u.hGlobal);
                ReleaseStgMedium(&mut first);
                let files = HDROP(second.u.hGlobal.0);
                assert_eq!(DragQueryFileW(files, u32::MAX, None), 2);
                for (i, path) in paths.iter().enumerate() {
                    let mut buf = [0u16; 128];
                    let n = DragQueryFileW(files, i as u32, Some(&mut buf)) as usize;
                    assert_eq!(
                        String::from_utf16(&buf[..n]).unwrap(),
                        path.to_string_lossy()
                    );
                }
                ReleaseStgMedium(&mut second);
            }
            // Reading and abandoning a paste must never acknowledge a cut.
            assert!(rx.is_empty());
            put(
                &reader,
                cf_performed_drop_effect(),
                effect.0,
                attempt % 2 == 0,
            )?;
            assert_eq!(performed.load(Ordering::Relaxed), effect.0);
            assert!(matches!(rx.try_recv(),
                Ok(fldr_model::app_state::BgResult::ClipboardPerformed {
                    effect: result, sequence: 17, paths: original,
                }) if result == effect.0 && original == *paths
            ));
            assert_eq!(
                read_value(&replacement, cf_preferred_drop_effect()),
                Some(DROPEFFECT_COPY.0)
            );
        }
        drop(reader);
        assert!(rx.is_disconnected());
    }
    Ok(())
}

#[test]
fn unsupported_and_abandoned_requests_do_not_consume_a_cut() -> Result<()> {
    use windows::Win32::System::Ole::DROPEFFECT_MOVE;
    let (tx, rx) = flume::unbounded();
    let data = FldrDataObject::with_extras(
        Arc::new(vec![PathBuf::from(r"C:\fixture.txt")]),
        DROPEFFECT_MOVE,
        Arc::default(),
        None,
        Some((tx, Arc::new(AtomicU32::new(28)))),
    )
    .unwrap();
    assert!(read_value(&data, private_id()).is_none());
    let mut hdrop = unsafe { data.GetData(&format(CF_HDROP.0))? };
    drop(rx);
    // Shutdown during a callback must tolerate a disconnected UI queue.
    put(&data, cf_performed_drop_effect(), DROPEFFECT_MOVE.0, false)?;
    drop(data);
    unsafe {
        assert!(GlobalSize(hdrop.u.hGlobal) > std::mem::size_of::<DROPFILES>());
        ReleaseStgMedium(&mut hdrop);
    }
    Ok(())
}
