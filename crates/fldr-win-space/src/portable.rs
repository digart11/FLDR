//! Session-scoped Windows Portable Devices objects. No device ID or object
//! identifier crosses the filesystem/clipboard boundary as a path.
use anyhow::{ensure, Context, Result};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{Read, Seek, Write},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows::{
    core::{AgileReference, Interface, HRESULT, HSTRING, PWSTR},
    Win32::{
        Devices::PortableDevices::*,
        Foundation::{PROPERTYKEY, S_FALSE, S_OK},
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IStream,
            StructuredStorage::{PropVariantClear, PropVariantToFileTime, PROPVARIANT},
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, STGC_DEFAULT,
        },
        System::Variant::{PSTF_UTC, VT_ERROR},
    },
};

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Device {
    id: String,
    pub name: String,
    pub capacity: Option<u64>,
    pub free: Option<u64>,
    pub storages: Vec<Storage>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Storage {
    pub name: String,
    pub capacity: Option<u64>,
    pub free: Option<u64>,
}

impl Device {
    fn new(id: String, name: String) -> Self {
        Self {
            id,
            name,
            capacity: None,
            free: None,
            storages: Vec::new(),
        }
    }

    /// Opaque WPD interface for the current attachment, never a filesystem path.
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn same_device(&self, other: &Device) -> bool {
        self.id.eq_ignore_ascii_case(&other.id)
    }

    /// Use only metadata already obtained by opening this device. Discovery
    /// must not open a session or ask the user to unlock every attached phone.
    pub fn update_storage(&mut self, rows: &[Object]) {
        self.storages = rows
            .iter()
            .filter(|row| row.storage)
            .map(|row| Storage {
                name: row.name.clone(),
                capacity: row.capacity,
                free: row.free,
            })
            .collect();
        // Do not represent a partial total as the capacity of the whole device.
        let sum = |value: fn(&Storage) -> Option<u64>| {
            if self.storages.is_empty() {
                return None;
            }
            self.storages
                .iter()
                .try_fold(0u64, |total, storage| total.checked_add(value(storage)?))
        };
        self.capacity = sum(|s| s.capacity);
        self.free = sum(|s| s.free);
    }

    pub fn retain_storage_from(&mut self, previous: &Device) {
        if self.same_device(previous) && self.storages.is_empty() {
            self.storages.clone_from(&previous.storages);
            self.capacity = previous.capacity;
            self.free = previous.free;
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Object {
    id: String,
    parent: String,
    persistent: Option<String>,
    pub name: String,
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
    pub folder: bool,
    pub storage: bool,
    pub capacity: Option<u64>,
    pub free: Option<u64>,
}
impl Object {
    /// Compare objects only within one live Session. IDs can be reused on reconnect.
    pub fn same_object(&self, other: &Self) -> bool {
        self.id == other.id && self.parent == other.parent && self.persistent == other.persistent
    }

    /// Only use within the live session which produced the verified ID set.
    pub fn still_present(&self, ids: &HashSet<String>) -> bool {
        ids.contains(&self.id)
    }

    // Free space and directory timestamps can legitimately change after any write.
    fn unchanged(&self, other: &Self) -> bool {
        self.same_object(other)
            && self.folder == other.folder
            && self.storage == other.storage
            && self.name == other.name
            && self.size == other.size
            && (self.folder || self.modified == other.modified)
    }
}

#[derive(Clone)]
pub enum Request {
    List,
    Create(String),
    Rename(Object, String),
    Delete(Vec<Object>),
    Upload(Vec<PathBuf>),
    Download(Vec<Object>, PathBuf),
    Preview(Object),
    Thumbnail(Object),
    GridThumbnail(Object, Arc<PreviewBudget>),
}
/// Budget original-file reads separately from WPD's thumbnail resources.
/// A fresh listing has a fresh budget. Failed or cancelled reads still count.
pub struct PreviewBudget(AtomicU64);
const MAX_PREVIEW_BYTES: u64 = 4 * 1024 * 1024;
impl Default for PreviewBudget {
    fn default() -> Self {
        Self(AtomicU64::new(16 * 1024 * 1024))
    }
}
// Limit fallback to the Shell/driver results for missing and unsupported
// thumbnail resources. Never request original data on a permissions failure.
fn missing_thumbnail(hr: HRESULT) -> bool {
    use windows::Win32::Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_NOT_FOUND, ERROR_NOT_SUPPORTED, E_INVALIDARG, E_NOTIMPL,
    };
    [
        ERROR_NOT_FOUND.to_hresult(),
        ERROR_FILE_NOT_FOUND.to_hresult(),
        ERROR_NOT_SUPPORTED.to_hresult(),
        E_NOTIMPL,
        E_INVALIDARG,
    ]
    .contains(&hr)
}
impl PreviewBudget {
    fn reserve(&self, o: &Object) -> Option<u64> {
        if o.folder || o.storage {
            return None;
        }
        let ext = o.name.rsplit_once('.')?.1.to_ascii_lowercase();
        if !matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "webp") {
            return None;
        }
        let size = o.size.filter(|n| (1..=MAX_PREVIEW_BYTES).contains(n))?;
        self.0
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(size)
            })
            .ok()?;
        Some(size)
    }
}
pub type PreviewDir = tempfile::TempDir;
pub enum Reply {
    Listing(Vec<Object>),
    Deleted {
        remaining: HashSet<String>,
        unverified: usize,
        deleted: usize,
        failed: Vec<(Object, String)>,
    },
    Preview(PreviewDir, PathBuf),
    Thumbnail(Vec<u8>),
    Done,
}

struct Property(PROPVARIANT);
impl Drop for Property {
    fn drop(&mut self) {
        unsafe {
            let _ = PropVariantClear(&mut self.0);
        }
    }
}

fn modified_time(values: &IPortableDeviceValues) -> Option<SystemTime> {
    unsafe {
        let date = Property(values.GetValue(&WPD_OBJECT_DATE_MODIFIED).ok()?);
        let ft = PropVariantToFileTime(&date.0, PSTF_UTC).ok()?;
        file_time((u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime))
    }
}

fn file_time(ticks: u64) -> Option<SystemTime> {
    const EPOCH: u64 = 116_444_736_000_000_000;
    if ticks == 0 || ticks > i64::MAX as u64 {
        return None;
    }
    let delta = ticks.abs_diff(EPOCH);
    let elapsed = Duration::new(delta / 10_000_000, ((delta % 10_000_000) * 100) as u32);
    if ticks >= EPOCH {
        UNIX_EPOCH.checked_add(elapsed)
    } else {
        UNIX_EPOCH.checked_sub(elapsed)
    }
}

fn storage_space(capacity: Option<u64>, free: Option<u64>) -> (Option<u64>, Option<u64>) {
    let capacity = capacity.filter(|&n| n != 0 && n != u64::MAX);
    let free = free.filter(|&n| n != u64::MAX && capacity.is_none_or(|total| n <= total));
    (capacity, free)
}

struct Apartment;
impl Apartment {
    fn enter() -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        }
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

unsafe fn owned(p: PWSTR) -> Result<String> {
    ensure!(!p.is_null(), "Empty response from device");
    let s = p.to_string();
    CoTaskMemFree(Some(p.0.cast()));
    Ok(s?)
}
fn text(v: &IPortableDeviceValues, key: &PROPERTYKEY) -> Result<String> {
    unsafe { owned(v.GetStringValue(key)?) }
}
fn values() -> Result<IPortableDeviceValues> {
    unsafe {
        Ok(CoCreateInstance(
            &PortableDeviceValues,
            None,
            CLSCTX_INPROC_SERVER,
        )?)
    }
}

/// Mass-storage devices are represented both by WPD and by normal drive
/// mounts. Resolve the device interface through Configuration Manager; do
/// not open every phone just to discover its transport.
fn filesystem_device(id: &str) -> bool {
    use windows_sys_copy::Win32::Devices::{
        DeviceAndDriverInstallation::{
            CM_Get_DevNode_PropertyW, CM_Get_Device_Interface_PropertyW, CM_Locate_DevNodeW,
            CR_SUCCESS,
        },
        Properties::{DEVPKEY_Device_InstanceId, DEVPKEY_Device_Service, DEVPROP_TYPE_STRING},
    };
    let mut instance = [0u16; 512];
    let mut service = [0u16; 128];
    let mut n = std::mem::size_of_val(&instance) as u32;
    let mut kind = 0;
    let mut node = 0;
    let interface: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
    unsafe {
        if CM_Get_Device_Interface_PropertyW(
            interface.as_ptr(),
            &DEVPKEY_Device_InstanceId,
            &mut kind,
            instance.as_mut_ptr().cast(),
            &mut n,
            0,
        ) != CR_SUCCESS
            || kind != DEVPROP_TYPE_STRING
            || !instance.contains(&0)
            || CM_Locate_DevNodeW(&mut node, instance.as_ptr(), 0) != CR_SUCCESS
        {
            return false;
        }
        n = std::mem::size_of_val(&service) as u32;
        if CM_Get_DevNode_PropertyW(
            node,
            &DEVPKEY_Device_Service,
            &mut kind,
            service.as_mut_ptr().cast(),
            &mut n,
            0,
        ) != CR_SUCCESS
            || kind != DEVPROP_TYPE_STRING
        {
            return false;
        }
    }
    String::from_utf16_lossy(&service)
        .trim_end_matches('\0')
        .eq_ignore_ascii_case("WUDFWpdFs")
}

pub fn devices() -> Result<Vec<Device>> {
    let _com = Apartment::enter()?;
    unsafe {
        let m: IPortableDeviceManager =
            CoCreateInstance(&PortableDeviceManager, None, CLSCTX_INPROC_SERVER)?;
        let mut n = 0;
        m.GetDevices(std::ptr::null_mut(), &mut n)?;
        if n == 0 {
            return Ok(vec![]);
        }
        let mut ids = vec![PWSTR::null(); n as usize];
        let result = m.GetDevices(ids.as_mut_ptr(), &mut n);
        let ids: Vec<_> = ids.into_iter().filter_map(|id| owned(id).ok()).collect();
        result?;
        let mut found = vec![];
        let mut seen = HashSet::new();
        for id in ids {
            // WPD also registers mass-storage volumes, already shown as drives.
            let key = id.to_ascii_lowercase();
            if key.is_empty()
                || !seen.insert(key.clone())
                || filesystem_device(&id)
                || (key.contains("wpdbusenum")
                    && (key.contains("volume{") || key.contains("usbstor")))
            {
                continue;
            }
            let interface = HSTRING::from(&id);
            let name = [true, false]
                .into_iter()
                .find_map(|friendly| {
                    let mut buf = [0u16; 512];
                    let mut len = buf.len() as u32;
                    if friendly {
                        m.GetDeviceFriendlyName(&interface, PWSTR(buf.as_mut_ptr()), &mut len)
                    } else {
                        m.GetDeviceDescription(&interface, PWSTR(buf.as_mut_ptr()), &mut len)
                    }
                    .ok()?;
                    let end = buf.iter().position(|&x| x == 0)?;
                    let name = String::from_utf16_lossy(&buf[..end]);
                    (!name.trim().is_empty()).then_some(name)
                })
                .unwrap_or_else(|| "Portable device".into());
            found.push(Device::new(id, name));
        }
        Ok(found)
    }
}

// Every snapshot is self-contained so a busy UI can drop one. Only a
// bounded prefix is duplicated. The final listing always contains all rows.
const MAX_PREVIEW_ROWS: usize = 512;
struct ListingPreview {
    last: Instant,
    published: usize,
    sample: usize,
}
impl ListingPreview {
    fn new() -> Self {
        Self { last: Instant::now(), published: 0, sample: 0 }
    }
    fn snapshot(&mut self, rows: &[Object], now: Instant) -> Option<Vec<Object>> {
        let count = rows.len();
        let elapsed = now.duration_since(self.last);
        if count <= self.published
            || (self.published == 0 && count < 16 && elapsed < Duration::from_millis(180))
            || (self.published != 0 && elapsed < Duration::from_millis(300))
        {
            return None;
        }
        self.last = now;
        self.published = count;
        // Report a count even after reaching the display limit. Recopy only
        // after significant growth, not every time the driver sends a batch.
        let end = count.min(MAX_PREVIEW_ROWS);
        if self.sample > 0 && end < (self.sample * 2).max(self.sample + 16)
            && (end < MAX_PREVIEW_ROWS || self.sample == MAX_PREVIEW_ROWS)
        {
            return Some(Vec::new());
        }
        self.sample = end;
        let mut snapshot = rows[..end].to_vec();
        sort_listing(&mut snapshot);
        Some(snapshot)
    }
}

fn sort_listing(rows: &mut [Object]) {
    rows.sort_by_cached_key(|o| (!o.folder, o.name.to_lowercase()));
}

/// Resolve only a unique folder on this connection. A duplicate or missing
/// component must stop at its parent, never choose a sibling by position.
pub fn unique_folder(rows: &[Object], name: &str) -> Option<Object> {
    let mut matches = rows.iter().filter(|o| o.folder && o.name == name);
    let first = matches.next()?;
    matches.next().is_none().then(|| first.clone())
}

/// Keep a single COM apartment and open session for the lifetime of a browser.
/// Transient object IDs are invalid after closing, including a USB reconnect.
pub struct Session {
    content: IPortableDeviceContent,
    props: IPortableDeviceProperties,
    keys: IPortableDeviceKeyCollection,
    device: IPortableDevice,
    _com: Apartment,
}
impl Drop for Session {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.Close();
        }
    }
}
impl Session {
    pub fn connect(d: &Device) -> Result<Self> {
        let com = Apartment::enter()?;
        unsafe {
            let device: IPortableDevice =
                CoCreateInstance(&PortableDeviceFTM, None, CLSCTX_INPROC_SERVER)?;
            let info = values()?;
            info.SetStringValue(&WPD_CLIENT_NAME, windows::core::w!("FLDR"))?;
            info.SetUnsignedIntegerValue(&WPD_CLIENT_MAJOR_VERSION, 1)?;
            info.SetUnsignedIntegerValue(&WPD_CLIENT_MINOR_VERSION, 5)?;
            info.SetUnsignedIntegerValue(&WPD_CLIENT_REVISION, 0)?;
            let id = HSTRING::from(&d.id);
            if device.Open(&id, &info).is_err() {
                info.SetUnsignedIntegerValue(&WPD_CLIENT_DESIRED_ACCESS, 0x80000000)?;
                device
                    .Open(&id, &info)
                    .context("Unlock the phone and select File Transfer over USB")?;
            }
            let content = device.Content()?;
            let props = content.Properties()?;
            let keys: IPortableDeviceKeyCollection =
                CoCreateInstance(&PortableDeviceKeyCollection, None, CLSCTX_INPROC_SERVER)?;
            for key in [
                WPD_OBJECT_NAME,
                WPD_OBJECT_SIZE,
                WPD_OBJECT_PARENT_ID,
                WPD_OBJECT_ORIGINAL_FILE_NAME,
                WPD_OBJECT_CONTENT_TYPE,
                WPD_FUNCTIONAL_OBJECT_CATEGORY,
                WPD_OBJECT_PERSISTENT_UNIQUE_ID,
                WPD_STORAGE_DESCRIPTION,
                WPD_STORAGE_CAPACITY,
                WPD_STORAGE_FREE_SPACE_IN_BYTES,
                WPD_OBJECT_DATE_MODIFIED,
            ] {
                keys.Add(&key)?;
            }
            Ok(Self {
                content,
                props,
                keys,
                device,
                _com: com,
            })
        }
    }
    fn object(&self, id: String) -> Result<Option<Object>> {
        unsafe {
            let v = self.props.GetValues(&HSTRING::from(&id), &self.keys)?;
            let kind = v.GetGuidValue(&WPD_OBJECT_CONTENT_TYPE)?;
            let storage = kind == WPD_CONTENT_TYPE_FUNCTIONAL_OBJECT;
            if storage
                && v.GetGuidValue(&WPD_FUNCTIONAL_OBJECT_CATEGORY).ok()
                    != Some(WPD_FUNCTIONAL_CATEGORY_STORAGE)
            {
                return Ok(None);
            }
            let folder = storage || kind == WPD_CONTENT_TYPE_FOLDER;
            let name = text(
                &v,
                if storage {
                    &WPD_STORAGE_DESCRIPTION
                } else {
                    &WPD_OBJECT_ORIGINAL_FILE_NAME
                },
            )
            .ok()
            .filter(|n| !n.is_empty())
            .or_else(|| text(&v, &WPD_OBJECT_NAME).ok())
            .context("Device returned no name")?;
            let (capacity, free) = if storage {
                storage_space(
                    v.GetUnsignedLargeIntegerValue(&WPD_STORAGE_CAPACITY).ok(),
                    v.GetUnsignedLargeIntegerValue(&WPD_STORAGE_FREE_SPACE_IN_BYTES)
                        .ok(),
                )
            } else {
                (None, None)
            };
            Ok(Some(Object {
                capacity,
                free,
                modified: if storage { None } else { modified_time(&v) },
                id,
                name,
                folder,
                storage,
                parent: text(&v, &WPD_OBJECT_PARENT_ID)?,
                persistent: text(&v, &WPD_OBJECT_PERSISTENT_UNIQUE_ID)
                    .ok()
                    .filter(|s| !s.is_empty()),
                size: v.GetUnsignedLargeIntegerValue(&WPD_OBJECT_SIZE).ok(),
            }))
        }
    }
    fn check(&self, obj: &Object) -> Result<()> {
        ensure!(
            self.object(obj.id.clone())?
                .is_some_and(|current| current.unchanged(obj)),
            "The item has changed. Refresh the device."
        );
        Ok(())
    }
    fn list(&self, parent: &str, p: &mut Progress) -> Result<Vec<Object>> {
        self.enumerate(parent, p, None)
    }

    /// Only the requested browser location can emit provisional rows.
    /// Ancestor resolution and mutation verification use complete lists.
    pub fn browse(
        &self,
        parent: Option<&Object>,
        p: &mut Progress,
        mut publish: impl FnMut(usize, Vec<Object>),
    ) -> Result<Reply> {
        let mut preview = ListingPreview::new();
        let mut observe = |rows: &[Object]| {
            if let Some(sample) = preview.snapshot(rows, Instant::now()) {
                publish(rows.len(), sample);
            }
        };
        self.read_listing(parent, p, Some(&mut observe))
    }

    fn read_listing(
        &self,
        parent: Option<&Object>,
        p: &mut Progress,
        observe: Option<&mut dyn FnMut(&[Object])>,
    ) -> Result<Reply> {
        p.check()?;
        if let Some(o) = parent {
            self.check(o)?;
        }
        let rows = self.enumerate(parent.map_or("DEVICE", |o| o.id.as_str()), p, observe)?;
        ensure!(
            parent.is_some() || !rows.is_empty(),
            "No storage available. Unlock the phone and select File Transfer over USB."
        );
        Ok(Reply::Listing(rows))
    }

    fn enumerate(
        &self,
        parent: &str,
        p: &mut Progress,
        mut observe: Option<&mut dyn FnMut(&[Object])>,
    ) -> Result<Vec<Object>> {
        let mut out = vec![];
        self.ids(parent, p, |id| {
                    if let Some(o) = self.object(id)? {
                        ensure!(o.parent == parent, "Device folder changed. Refresh.");
                        if parent != "DEVICE" || o.storage {
                            out.push(o);
                            if let Some(observe) = observe.as_mut() {
                                observe(&out);
                            }
                        }
                    }
            Ok(())
        })?;
        sort_listing(&mut out);
        p.check()?;
        Ok(out)
    }
    // Verification needs only the identities in the confirmed parent. Do not
    // block the delete result on a GetValues round trip for every photograph.
    fn ids(&self, parent: &str, p: &mut Progress,
        mut visit: impl FnMut(String) -> Result<()>,
    ) -> Result<HashSet<String>> {
        let mut seen = HashSet::new();
        unsafe {
            p.check()?;
            let iter = self.content.EnumObjects(0, &HSTRING::from(parent), None)?;
            loop {
                p.check()?;
                let mut ids = [PWSTR::null(); 32];
                let mut got = 0;
                let hr = iter.Next(&mut ids, &mut got);
                let batch: Vec<_> = ids
                    .into_iter()
                    .filter(|s| !s.is_null())
                    .map(|s| owned(s))
                    .collect();
                hr.ok()?;
                p.check()?;
                if got == 0 {
                    break;
                }
                ensure!(batch.len() == got as usize, "Interrupted device listing");
                for id in batch {
                    p.check()?;
                    p.add(0); // Long listings are progress, even without file bytes.
                    let id = id?;
                    ensure!(!id.is_empty() && seen.insert(id.clone()), "Device returned duplicate objects");
                    visit(id)?;
                }
            }
        }
        p.check()?;
        Ok(seen)
    }

    fn vacant(&self, parent: &str, name: &str, p: &mut Progress) -> Result<()> {
        valid_name(name)?;
        let key = name.to_lowercase();
        ensure!(
            !self
                .list(parent, p)?
                .iter()
                .any(|o| o.name.to_lowercase() == key),
            "An item named {name} already exists"
        );
        Ok(())
    }
    fn create_values(
        &self,
        parent: &str,
        name: &str,
        size: Option<u64>,
    ) -> Result<IPortableDeviceValues> {
        let v = values()?;
        unsafe {
            v.SetStringValue(&WPD_OBJECT_PARENT_ID, &HSTRING::from(parent))?;
            v.SetStringValue(&WPD_OBJECT_NAME, &HSTRING::from(name))?;
            v.SetStringValue(&WPD_OBJECT_ORIGINAL_FILE_NAME, &HSTRING::from(name))?;
            if let Some(size) = size {
                v.SetGuidValue(&WPD_OBJECT_CONTENT_TYPE, &WPD_CONTENT_TYPE_GENERIC_FILE)?;
                v.SetGuidValue(&WPD_OBJECT_FORMAT, &WPD_OBJECT_FORMAT_UNSPECIFIED)?;
                v.SetUnsignedLargeIntegerValue(&WPD_OBJECT_SIZE, size)?;
            } else {
                v.SetGuidValue(&WPD_OBJECT_CONTENT_TYPE, &WPD_CONTENT_TYPE_FOLDER)?;
                v.SetGuidValue(&WPD_OBJECT_FORMAT, &WPD_OBJECT_FORMAT_PROPERTIES_ONLY)?;
            }
        }
        Ok(v)
    }
    fn mkdir(&self, parent: &str, name: &str) -> Result<String> {
        unsafe {
            let mut id = PWSTR::null();
            self.content.CreateObjectWithPropertiesOnly(
                &self.create_values(parent, name, None)?,
                &mut id,
            )?;
            let id = owned(id)?;
            let o = self
                .object(id.clone())?
                .context("Cannot verify the new folder")?;
            ensure!(
                o.folder && !o.storage && o.name == name && o.parent == parent,
                "Unexpected device folder"
            );
            Ok(id)
        }
    }
    fn stream(&self, o: &Object, key: &PROPERTYKEY) -> Result<IStream> {
        unsafe {
            let mut stream = None;
            let mut chunk = 0;
            self.content.Transfer()?.GetStream(
                &HSTRING::from(&o.id),
                key,
                0,
                &mut chunk,
                &mut stream,
            )?;
            stream.context("Device did not return a stream")
        }
    }

    fn upload(&self, parent: &str, path: &Path, depth: usize, p: &mut Progress) -> Result<()> {
        p.check()?;
        ensure!(depth < 128, "Folder nesting is too deep");
        let name = path
            .file_name()
            .and_then(|x| x.to_str())
            .context("Unsupported local filename")?;
        valid_name(name)?;
        let meta = fs::symlink_metadata(path)?;
        ensure!(
            meta.file_attributes() & 0x400 == 0,
            "Links and reparse points cannot be uploaded"
        );
        p.check()?;
        if meta.is_dir() {
            let id = self.mkdir(parent, name)?;
            for child in fs::read_dir(path)? {
                self.upload(&id, &child?.path(), depth + 1, p)?;
            }
        } else {
            ensure!(meta.is_file(), "Unsupported local object");
            let mut input = File::options().read(true).share_mode(1).open(path)?;
            let size = input.metadata()?.len();
            let v = self.create_values(parent, name, Some(size))?;
            unsafe {
                let mut output = None;
                let mut chunk = 0;
                p.check()?;
                self.content.CreateObjectWithPropertiesAndData(
                    &v,
                    &mut output,
                    &mut chunk,
                    std::ptr::null_mut(),
                )?;
                let output = output.context("No writable device stream")?;
                let result = (|| -> Result<()> {
                    let mut buf = vec![0; chunk.clamp(4096, 256 * 1024) as usize];
                    let mut sent = 0u64;
                    loop {
                        p.check()?;
                        let n = input.read(&mut buf)?;
                        p.check()?;
                        if n == 0 {
                            break;
                        }
                        let mut written = 0;
                        output
                            .Write(buf.as_ptr().cast(), n as u32, Some(&mut written))
                            .ok()?;
                        ensure!(written as usize == n, "Incomplete device write");
                        sent += n as u64;
                        p.add(n);
                    }
                    ensure!(sent == size, "Local file changed");
                    p.check()?;
                    output.Commit(STGC_DEFAULT)?;
                    Ok(())
                })();
                if let Err(e) = result {
                    let _ = output.Revert();
                    return Err(e);
                }
                let id = owned(output.cast::<IPortableDeviceDataStream>()?.GetObjectID()?)?;
                drop(output);
                let o = self
                    .object(id)?
                    .context("Cannot verify the uploaded file")?;
                ensure!(
                    o.name == name && o.parent == parent && o.size == Some(size),
                    "Device metadata mismatch after upload"
                );
                input.rewind()?;
                let verify = self.stream(&o, &WPD_RESOURCE_DEFAULT)?;
                let mut scratch = vec![0; 256 * 1024];
                receive(&verify, size, p, false, |bytes| {
                    input.read_exact(&mut scratch[..bytes.len()])?;
                    ensure!(
                        &scratch[..bytes.len()] == bytes,
                        "Upload read-back mismatch"
                    );
                    Ok(())
                })?;
            }
            p.files += 1;
            p.add(0);
        }
        Ok(())
    }

    fn download(&self, o: &Object, dir: &Path, depth: usize, p: &mut Progress) -> Result<()> {
        p.check()?;
        ensure!(
            depth < 128 && !o.storage,
            "Choose a folder or file inside storage"
        );
        valid_name(&o.name)?;
        let dest = dir.join(&o.name);
        self.check(o)?;
        p.check()?;
        if o.folder {
            fs::create_dir(&dest).context(
                "Cannot create destination folder. Choose a new name or empty destination",
            )?;
            for child in self.list(&o.id, p)? {
                self.download(&child, &dest, depth + 1, p)?;
            }
        } else {
            let size = o.size.context("Cannot verify file length on this device")?;
            let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
            let stream = self.stream(o, &WPD_RESOURCE_DEFAULT)?;
            receive(&stream, size, p, true, |buf| {
                tmp.write_all(buf)?;
                Ok(())
            })?;
            tmp.as_file().sync_all()?;
            self.check(o)?;
            p.check()?;
            tmp.persist_noclobber(&dest)
                .context("Cannot save file. Existing files are never replaced")?;
            p.files += 1;
            p.add(0);
        }
        Ok(())
    }
    pub fn execute(
        &self,
        parent: Option<&Object>,
        request: Request,
        p: &mut Progress,
    ) -> Result<Reply> {
        if matches!(request, Request::List) {
            return self.read_listing(parent, p, None);
        }
        p.check()?;
        if let Some(o) = parent {
            self.check(o)?;
            p.check()?;
        }
        let id = parent.map_or("DEVICE", |o| o.id.as_str());
        ensure!(parent.is_some(), "Open a storage location first");
        let check = |o: &Object| -> Result<()> {
            ensure!(
                o.parent == id && !o.storage,
                "Select an item in the current folder"
            );
            self.check(o)
        };
        let budget = match &request {
            Request::GridThumbnail(_, budget) => Some(budget.clone()),
            _ => None,
        };
        match request {
            Request::List => unreachable!(),
            Request::Create(name) => {
                self.vacant(id, &name, p)?;
                p.check()?;
                self.mkdir(id, &name)?;
            }
            Request::Rename(o, name) => {
                self.vacant(id, &name, p)?;
                check(&o)?;
                p.check()?;
                unsafe {
                    let v = values()?;
                    let key = if o.folder {
                        WPD_OBJECT_NAME
                    } else {
                        WPD_OBJECT_ORIGINAL_FILE_NAME
                    };
                    v.SetStringValue(&key, &HSTRING::from(&name))?;
                    p.check()?;
                    let r = self.props.SetValues(&HSTRING::from(&o.id), &v)?;
                    if let Ok(code) = r.GetErrorValue(&key) {
                        code.ok()?;
                    }
                    ensure!(
                        self.object(o.id)?.is_some_and(|after| after.name == name),
                        "Device did not confirm the rename"
                    );
                }
            }
            Request::Delete(targets) => {
                let monitor = p.delete.clone().unwrap_or_default();
                return delete_batch(
                    parent.context("Open a storage location first")?,
                    targets,
                    p,
                    |o| self.check(o),
                    |o, p| self.ids(&o.id, p, |_| Ok(())),
                    |items, p| monitor.invoke(&self.content, items, p),
                );
            }
            Request::Upload(paths) => {
                for path in paths {
                    self.vacant(
                        id,
                        path.file_name()
                            .and_then(|x| x.to_str())
                            .context("Invalid name")?,
                        p,
                    )?;
                    self.upload(id, &path, 0, p)?;
                }
            }
            Request::Download(items, dir) => {
                for o in items {
                    check(&o)?;
                    self.download(&o, &dir, 0, p)?;
                }
            }
            Request::Preview(o) => {
                check(&o)?;
                let size = o.size.context("Device did not report this file's size. Refresh and try again.")?;
                ensure!(!o.folder && (1..=QUICK_VIEW_LIMIT).contains(&size),
                    "Quick View requires a non-empty file up to 128 MiB");
                p.check()?;
                let stream = self.stream(&o, &WPD_RESOURCE_DEFAULT)
                    .context("Cannot open the device file. Check that the phone is unlocked.")?;
                let (dir, path) = stage_preview(&stream, &o.name, size, p)?;
                drop(stream);
                self.check(&o)?;
                p.check()?;
                return Ok(Reply::Preview(dir, path));
            }
            Request::Thumbnail(o) | Request::GridThumbnail(o, _) => {
                check(&o)?;
                p.check()?;
                let mut data = vec![];
                match self.stream(&o, &WPD_RESOURCE_THUMBNAIL) {
                    Ok(stream) => read_chunks(&stream, p, |buf| {
                        ensure!(
                            data.len() + buf.len() <= MAX_PREVIEW_BYTES as usize,
                            "Thumbnail is too large"
                        );
                        data.extend_from_slice(buf);
                        Ok(())
                    })?,
                    Err(error) => {
                        p.check()?;
                        // Only fall back for an absent/unsupported resource.
                        // A locked or disconnected phone is not a preview miss.
                        if !error
                            .downcast_ref::<windows::core::Error>()
                            .is_some_and(|e| missing_thumbnail(e.code()))
                        {
                            return Err(error);
                        }
                        let Some(size) = budget.and_then(|budget| budget.reserve(&o)) else {
                            return Err(error).context("Device has no thumbnail for this file");
                        };
                        let stream = self.stream(&o, &WPD_RESOURCE_DEFAULT)?;
                        receive(&stream, size, p, false, |buf| {
                            data.extend_from_slice(buf);
                            Ok(())
                        })?;
                    }
                }
                p.check()?;
                return Ok(Reply::Thumbnail(data));
            }
        }
        Ok(Reply::Done)
    }
}

// Keep individual WPD calls bounded. While inside Delete the driver cannot
// provide a heartbeat, and a retired session must not submit another batch.
const DELETE_BATCH_SIZE: usize = 16;

fn delete_batch(
    parent: &Object,
    targets: Vec<Object>,
    p: &mut Progress,
    mut check: impl FnMut(&Object) -> Result<()>,
    mut list: impl FnMut(&Object, &mut Progress) -> Result<HashSet<String>>,
    mut submit: impl FnMut(&[&Object], &Progress) -> Result<Vec<Option<String>>>,
) -> Result<Reply> {
    p.check()?;
    ensure!(
        parent.folder && !targets.is_empty(),
        "Select items to delete"
    );
    // Reject an invalid selection in its entirety before the first mutation.
    // Never resolve names or turn a folder into a list of descendant IDs.
    let mut seen = HashSet::new();
    for o in &targets {
        ensure!(
            o.parent == parent.id
                && !o.storage
                && !o.id.is_empty()
                && !o.id.contains('\0')
                && o.id != "DEVICE"
                && o.id != parent.id
                && seen.insert(o.id.as_str()),
            "Invalid device selection. Refresh the folder."
        );
        ensure!(
            !o.folder || targets.len() == 1,
            "Select only files or one empty folder"
        );
    }
    let mut errors = vec![None; targets.len()];
    let mut uncertain = vec![false; targets.len()];
    for (batch, group) in targets.chunks(DELETE_BATCH_SIZE).enumerate() {
        let start = batch * DELETE_BATCH_SIZE;
        p.check()?;
        check(parent)?;
        let mut pending = Vec::new();
        let mut indices = Vec::new();
        for (offset, o) in group.iter().enumerate() {
            p.check()?;
            // Revalidate the confirmed snapshot, including its parent, type,
            // persistent ID and metadata. Stale rows never enter the ID list.
            match check(o) {
                Ok(()) if o.folder && !list(o, p)?.is_empty() => {
                    errors[start + offset] = Some("Only empty folders can be deleted".into());
                }
                Ok(()) => {
                    pending.push(o);
                    indices.push(start + offset);
                }
                Err(e) => errors[start + offset] = Some(format!("{e:#}")),
            }
            p.add(0);
        }
        if pending.is_empty() {
            continue;
        }
        p.check()?;
        let result = submit(&pending, p).and_then(|statuses| {
            ensure!(
                statuses.len() == indices.len(),
                "Incomplete device deletion results"
            );
            Ok(statuses)
        });
        p.check()?;
        p.add(0);
        match result {
            Ok(statuses) => {
                for (index, error) in indices.into_iter().zip(statuses) {
                    errors[index] = error;
                }
            }
            Err(e) => {
                // A transport failure can follow a partial mutation. Never
                // replay any ID, or send further groups on an uncertain result.
                for index in indices {
                    uncertain[index] = true;
                    errors[index] = Some(format!("Unverified: {e:#}"));
                }
                errors[start + group.len()..].fill(Some("Not attempted after device error".into()));
                break;
            }
        }
    }
    // Never retry on a transport error. An empty or truncated response after
    // disconnect must not certify success against a different folder.
    if let Some(monitor) = &p.delete {
        if monitor.submitted() {
            monitor.phase.store(3, Ordering::Release);
        }
    }
    p.check()?;
    check(parent)?;
    let remaining = list(parent, p).context("Could not verify deletion")?;
    p.check()?;
    check(parent)?;
    p.check()?;
    let count = targets.len();
    let mut failed = Vec::new();
    let mut unverified = 0;
    for ((o, error), unknown) in targets.into_iter().zip(errors).zip(uncertain) {
        if let Some(reason) = error {
            unverified += usize::from(unknown);
            failed.push((o, reason));
        } else if o.still_present(&remaining) {
            unverified += 1;
            failed.push((o, "Device did not confirm deletion".into()));
        }
    }
    Ok(Reply::Deleted {
        remaining,
        deleted: count - failed.len(),
        failed,
        unverified,
    })
}

/// Reattach selected rows and scroll anchors within the same live session.
/// Both listings have unique IDs (checked by Session::list). A reused ID,
/// changed snapshot or same-name replacement must never inherit selection.
pub fn refreshed_indices(
    previous: &[(usize, Object)],
    current: &[Object],
) -> HashMap<usize, usize> {
    let wanted: HashMap<_, _> = previous
        .iter()
        .map(|(i, o)| (o.id.as_str(), (*i, o)))
        .collect();
    if wanted.is_empty() {
        return HashMap::new();
    }
    current
        .iter()
        .enumerate()
        .filter_map(|(index, object)| {
            let &(old, snapshot) = wanted.get(object.id.as_str())?;
            object.unchanged(snapshot).then_some((old, index))
        })
        .collect()
}

/// Only reselect exact failed snapshots, never a replacement at a reused ID.
pub fn failed_delete_indices(rows: &[Object], failed: &[(Object, String)]) -> Vec<usize> {
    let by_id: HashMap<_, _> = failed.iter().map(|(o, _)| (o.id.as_str(), o)).collect();
    rows.iter()
        .enumerate()
        .filter_map(|(i, row)| {
            by_id
                .get(row.id.as_str())
                .is_some_and(|target| row.unchanged(target))
                .then_some(i)
        })
        .collect()
}

/// Published only while the worker is inside a non-recursive Delete call.
/// Cancel affects the whole WPD session. Only use it on a retired session
/// that cannot start another job, never on an active upload stream.
#[derive(Default)]
pub struct DeleteMonitor {
    phase: AtomicU8,
    attempted: std::sync::atomic::AtomicUsize,
    active: Mutex<Option<AgileReference<IPortableDeviceContent>>>,
}
impl DeleteMonitor {
    pub fn stage(&self) -> &'static str {
        match self.phase.load(Ordering::Acquire) {
            1 => "deleting selected items",
            2 => "checking the device response",
            3 => "verifying the selected IDs",
            _ => "checking the selection before deletion",
        }
    }
    pub fn attempted(&self) -> usize {
        self.attempted.load(Ordering::Acquire)
    }
    pub fn submitted(&self) -> bool {
        self.phase.load(Ordering::Acquire) != 0
    }
    pub fn interrupt(&self) {
        let Some(handle) = self.active.lock().ok().and_then(|mut h| h.take()) else {
            return;
        };
        let _ = std::thread::Builder::new()
            .name("fldr-wpd-cancel".into())
            .spawn(move || {
                if let Ok(_com) = Apartment::enter() {
                    if let Ok(content) = handle.resolve() {
                        unsafe {
                            let _ = content.Cancel();
                        }
                    }
                    drop(handle);
                }
            });
    }
    fn invoke(
        &self,
        content: &IPortableDeviceContent,
        items: &[&Object],
        progress: &Progress,
    ) -> Result<Vec<Option<String>>> {
        let ids: IPortableDevicePropVariantCollection = unsafe {
            CoCreateInstance(
                &PortableDevicePropVariantCollection,
                None,
                CLSCTX_INPROC_SERVER,
            )?
        };
        let v = values()?;
        for o in items {
            unsafe {
                v.SetStringValue(&WPD_OBJECT_ID, &HSTRING::from(&o.id))?;
                let target = Property(v.GetValue(&WPD_OBJECT_ID)?);
                ids.Add(&target.0)?;
            }
        }
        let handle = AgileReference::new(content).ok();
        if let Ok(mut slot) = self.active.lock() {
            *slot = handle;
        }
        // Publish potential submission before the final cancellation check
        // so racing timeouts cannot falsely promise no deletion.
        self.attempted.fetch_add(items.len(), Ordering::Release);
        self.phase.store(1, Ordering::Release);
        let operation = progress.check().map(|()| {
            // The generated Delete wrapper turns S_FALSE into Ok. Keep the
            // HRESULT so missing statuses cannot hide a partial failure.
            // Both input references live through the call. Adopt exactly
            // one owned COM reference for a non-null output, even on error.
            let mut raw = std::ptr::null_mut();
            let hr = unsafe {
                (content.vtable().Delete)(
                    content.as_raw(),
                    PORTABLE_DEVICE_DELETE_NO_RECURSION.0 as u32,
                    ids.as_raw(),
                    &mut raw,
                )
            };
            let results = (!raw.is_null())
                .then(|| unsafe { IPortableDevicePropVariantCollection::from_raw(raw) });
            (hr, results)
        });
        drop(self.active.lock().ok().and_then(|mut slot| slot.take()));
        let (hr, results) = operation?;
        self.phase.store(2, Ordering::Release);
        delete_results(hr, results.as_ref(), items.len())
    }
}

fn delete_results(
    hr: HRESULT,
    results: Option<&IPortableDevicePropVariantCollection>,
    expected: usize,
) -> Result<Vec<Option<String>>> {
    hr.ok().context("The phone could not complete deletion")?;
    ensure!(hr == S_OK || hr == S_FALSE, "Unexpected deletion status");
    let mut count = 0;
    if let Some(results) = results {
        unsafe { results.GetCount(&raw mut count)? };
    }
    // On S_OK some drivers omit the optional collection. delete_batch
    // still checks that each selected ID disappeared in a fresh listing.
    if count == 0 && hr == S_OK {
        return Ok(vec![None; expected]);
    }
    ensure!(
        count as usize == expected,
        "Incomplete device deletion results"
    );
    let results = results.context("Missing device deletion results")?;
    let mut statuses = Vec::with_capacity(expected);
    for index in 0..count {
        let mut item = Property(PROPVARIANT::default());
        unsafe { results.GetAt(index, &raw mut item.0) }
            .context("No deletion result for the item")?;
        // A valid rejection belongs to one item. A malformed response makes
        // this entire submission uncertain and must stop further batches.
        let status = check_delete_result(&item.0)?
            .ok()
            .context("The phone rejected deletion");
        statuses.push(status.err().map(|e| format!("{e:#}")));
    }
    ensure!(
        hr == S_OK || statuses.iter().any(Option::is_some),
        "Device reported a failure without identifying the affected item"
    );
    Ok(statuses)
}

fn check_delete_result(value: &PROPVARIANT) -> Result<HRESULT> {
    unsafe {
        let data = &value.Anonymous.Anonymous;
        ensure!(data.vt == VT_ERROR, "Invalid device deletion result");
        let status = HRESULT(data.Anonymous.scode);
        ensure!(status == S_OK || status.is_err(), "Invalid deletion status");
        Ok(status)
    }
}

pub struct Progress {
    delete: Option<Arc<DeleteMonitor>>,
    stop: Arc<AtomicBool>,
    bytes: u64,
    files: usize,
    last: Instant,
    update: Box<dyn Fn(usize, u64)>,
}
impl Progress {
    pub fn new(stop: Arc<AtomicBool>, update: impl Fn(usize, u64) + 'static) -> Self {
        Self {
            delete: None,
            stop,
            bytes: 0,
            files: 0,
            last: Instant::now(),
            update: Box::new(update),
        }
    }
    pub fn track_delete(&mut self, monitor: Arc<DeleteMonitor>) {
        self.delete = Some(monitor);
    }
    fn check(&self) -> Result<()> {
        ensure!(!self.stop.load(Ordering::Acquire), "Cancelled");
        Ok(())
    }
    fn add(&mut self, n: usize) {
        self.bytes += n as u64;
        if self.last.elapsed().as_millis() >= 120 {
            (self.update)(self.files, self.bytes);
            self.last = Instant::now();
        }
    }
}
fn read_chunks(
    stream: &IStream,
    p: &Progress,
    mut sink: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        p.check()?;
        let mut n = 0;
        let status =
            unsafe { stream.Read(buf.as_mut_ptr().cast(), buf.len() as u32, Some(&mut n)) };
        status.ok()?;
        p.check()?;
        if n == 0 {
            break;
        }
        sink(buf.get(..n as usize).context("Invalid device response")?)?;
        if status.0 == 1 {
            break;
        }
    }
    Ok(())
}
fn receive(
    stream: &IStream,
    size: u64,
    p: &mut Progress,
    count: bool,
    mut sink: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let mut total = 0;
    let mut buf = vec![0u8; 256 * 1024];
    while total < size {
        p.check()?;
        let mut n = 0;
        let capacity = (size - total).min(buf.len() as u64) as u32;
        unsafe {
            stream
                .Read(buf.as_mut_ptr().cast(), capacity, Some(&mut n))
                .ok()?;
        }
        p.check()?;
        ensure!(n > 0 && n <= capacity, "Incomplete device stream");
        sink(&buf[..n as usize])?;
        p.add(if count { n as usize } else { 0 });
        total += n as u64;
    }
    Ok(())
}
/// Device labels are display data. Only a short type suffix can enter
/// the private temporary directory used by the local Quick View codecs.
pub const QUICK_VIEW_LIMIT: u64 = 128 * 1024 * 1024;

fn preview_filename(name: &str) -> String {
    let suffix = name.rsplit_once('.').map(|(_, ext)| ext)
        .filter(|ext| !ext.is_empty() && ext.len() <= 32 && ext.bytes().all(|b| b.is_ascii_alphanumeric()))
        .unwrap_or("bin");
    format!("preview.{suffix}")
}

fn stage_preview(
    stream: &IStream, name: &str, size: u64, p: &mut Progress,
) -> Result<(PreviewDir, PathBuf)> {
    ensure!((1..=QUICK_VIEW_LIMIT).contains(&size), "Quick View requires a non-empty file up to 128 MiB");
    p.check()?;
    let dir = tempfile::Builder::new().prefix("FLDR-QuickView-").tempdir()?;
    let path = dir.path().join(preview_filename(name));
    let mut file = File::create_new(&path).context("Cannot create the Quick View temporary file")?;
    receive(stream, size, p, true, |chunk| {
        file.write_all(chunk)?;
        Ok(())
    }).context("Cannot read the entire device file")?;
    file.flush()?;
    drop(file);
    p.check()?;
    Ok((dir, path))
}

fn valid_name(name: &str) -> Result<()> {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(
        stem.as_str(),
        "CON" | "NUL" | "AUX" | "PRN" | "CONIN$" | "CONOUT$"
    ) || (stem.starts_with("COM") || stem.starts_with("LPT"))
        && stem[3..].chars().count() == 1
        && stem.ends_with(['1', '2', '3', '4', '5', '6', '7', '8', '9', '¹', '²', '³']);
    ensure!(
        !reserved
            && !name.is_empty()
            && !name.ends_with(['.', ' '])
            && !name
                .chars()
                .any(|c| c.is_control() || r#"\/:*?"<>|"#.contains(c)),
        "Unsupported file or folder name"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn storage(id: &str, capacity: Option<u64>, free: Option<u64>) -> Object {
        let (capacity, free) = storage_space(capacity, free);
        Object {
            id: id.into(),
            parent: "DEVICE".into(),
            persistent: Some(id.into()),
            name: id.into(),
            size: None,
            modified: None,
            folder: true,
            storage: true,
            capacity,
            free,
        }
    }

    #[test]
    fn portable_reconnect_requires_an_unambiguous_live_folder() {
        let mut file = storage("Pictures", None, None);
        file.folder = false;
        let mut rows = vec![file];
        assert!(unique_folder(&rows, "Pictures").is_none());
        rows.push(storage("Pictures", None, None));
        assert!(unique_folder(&rows, "Pictures").unwrap().same_object(&rows[1]));
        assert!(unique_folder(&rows, "Gone").is_none());
        let mut duplicate = rows[1].clone();
        duplicate.id = "other".into();
        rows.push(duplicate);
        assert!(unique_folder(&rows, "Pictures").is_none());
    }

    #[test]
    fn portable_progressive_rows_are_sorted_bounded_and_throttled() {
        let rows: Vec<_> = (0..2048).rev().map(|i| {
            let mut row = storage(&format!("DCIM {i:04}"), None, None);
            row.folder = i % 5 == 0;
            row
        }).collect();
        let mut previews = ListingPreview::new();
        let start = previews.last;
        assert!(previews.snapshot(&rows[..15], start).is_none());
        let first = previews.snapshot(&rows[..16], start).unwrap();
        let mut expected = rows[..16].to_vec();
        sort_listing(&mut expected);
        assert!(first == expected);
        assert!(previews.snapshot(&rows[..200], start + Duration::from_millis(250)).is_none());
        let large = previews.snapshot(&rows[..1000], start + Duration::from_secs(1)).unwrap();
        assert_eq!(large.len(), MAX_PREVIEW_ROWS);
        assert!(previews.snapshot(&rows, start + Duration::from_secs(2)).unwrap().is_empty());
        assert!(previews.snapshot(&rows, start + Duration::from_secs(3)).is_none());
        let mut slow = ListingPreview::new();
        assert_eq!(slow.snapshot(&rows[..1], slow.last + Duration::from_secs(1)).unwrap().len(), 1);
    }

    #[test]
    fn portable_refresh_restores_only_unchanged_session_objects() {
        let before: Vec<_> = ["one", "two", "three", "four", "five", "gone"]
            .into_iter().map(|id| storage(id, Some(100), Some(40))).collect();
        let mut after: Vec<_> = before[..5].iter().rev().cloned().collect();
        after[0].parent = "other".into();
        after[1].persistent = Some("replacement".into());
        after[2].name = "renamed".into();
        after[3].free = Some(5);
        after[4].id = "same-name-different-id".into();
        let tracked: Vec<_> = before.into_iter().enumerate().collect();
        assert_eq!(refreshed_indices(&tracked, &after), HashMap::from([(1, 3)]));
        assert!(refreshed_indices(&tracked[2..], &after).is_empty());
    }

    #[test]
    fn portable_preview_does_not_request_originals_for_access_or_transport_errors() {
        use windows::Win32::Foundation::{
            ERROR_DEVICE_NOT_CONNECTED, ERROR_NOT_FOUND, E_ACCESSDENIED,
        };
        assert!(missing_thumbnail(ERROR_NOT_FOUND.to_hresult()));
        assert!(!missing_thumbnail(ERROR_DEVICE_NOT_CONNECTED.to_hresult()));
        assert!(!missing_thumbnail(E_ACCESSDENIED));
    }

    #[test]
    fn portable_preview_reads_only_known_small_rasters_within_budget() {
        let budget = PreviewBudget::default();
        let mut file = storage("photo.JPG", None, None);
        file.name = "photo.JPG".into();
        file.size = Some(MAX_PREVIEW_BYTES);
        assert!(budget.reserve(&file).is_none());
        file.folder = false;
        file.storage = false;
        for size in [None, Some(0), Some(MAX_PREVIEW_BYTES + 1)] {
            file.size = size;
            assert!(budget.reserve(&file).is_none());
        }
        file.size = Some(MAX_PREVIEW_BYTES);
        file.name = "song.mp3".into();
        assert!(budget.reserve(&file).is_none());
        file.name = "phone.JPG".into();
        for _ in 0..4 {
            assert_eq!(budget.reserve(&file), file.size);
        }
        assert!(budget.reserve(&file).is_none());
    }
    #[test]
    fn portable_delete_reads_individual_errors_and_rejects_invalid_results() {
        let mut result = PROPVARIANT::default();
        assert!(check_delete_result(&result).is_err());
        unsafe {
            let data = &mut *result.Anonymous.Anonymous;
            data.vt = VT_ERROR;
            data.Anonymous.scode = 0;
            assert!(check_delete_result(&result).is_ok());
            (*result.Anonymous.Anonymous).Anonymous.scode = 1;
            assert!(check_delete_result(&result).is_err());
            (*result.Anonymous.Anonymous).Anonymous.scode = 0x80070005u32 as i32;
        }
        assert!(check_delete_result(&result).unwrap().is_err());
    }

    #[test]
    fn portable_delete_accepts_optional_success_but_requires_ordered_partial_results() -> Result<()>
    {
        use windows::Win32::Foundation::E_ACCESSDENIED;
        assert_eq!(delete_results(S_OK, None, 2)?, [None, None]);
        assert!(delete_results(S_FALSE, None, 2).is_err());
        assert!(delete_results(E_ACCESSDENIED, None, 2).is_err());

        // Exercise the same WPD value collection as a driver would return,
        // in memory with no device session and no calls to Delete.
        let _com = Apartment::enter()?;
        let results: IPortableDevicePropVariantCollection = unsafe {
            CoCreateInstance(
                &PortableDevicePropVariantCollection,
                None,
                CLSCTX_INPROC_SERVER,
            )?
        };
        assert_eq!(delete_results(S_OK, Some(&results), 2)?, [None, None]);
        assert!(delete_results(S_FALSE, Some(&results), 2).is_err());
        for hr in [S_OK, E_ACCESSDENIED, S_OK] {
            let mut item = Property(PROPVARIANT::default());
            unsafe {
                let data = &mut *item.0.Anonymous.Anonymous;
                data.vt = VT_ERROR;
                data.Anonymous.scode = hr.0;
                results.Add(&item.0)?;
            }
        }
        assert!(delete_results(S_FALSE, Some(&results), 4).is_err());
        let statuses = delete_results(S_FALSE, Some(&results), 3)?;
        assert_eq!(
            statuses.iter().map(Option::is_some).collect::<Vec<_>>(),
            [false, true, false]
        );
        let mut invalid = Property(PROPVARIANT::default());
        unsafe {
            let data = &mut *invalid.0.Anonymous.Anonymous;
            data.vt = VT_ERROR;
            data.Anonymous.scode = S_FALSE.0;
            results.Add(&invalid.0)?;
        }
        assert!(delete_results(S_FALSE, Some(&results), 4).is_err());
        Ok(())
    }

    // In-memory device fixtures. Tests never open a WPD connection.
    fn deletion_fixture(n: usize) -> (Object, Vec<Object>, Progress) {
        let parent = storage("test", None, None);
        let files = (0..n)
            .map(|i| Object {
                parent: parent.id.clone(),
                folder: false,
                storage: false,
                ..storage(&i.to_string(), None, None)
            })
            .collect();
        let p = Progress::new(Arc::default(), |_, _| {});
        (parent, files, p)
    }

    #[test]
    fn portable_delete_reuses_only_a_verified_snapshot() {
        let (parent, files, mut p) = deletion_fixture(5);
        let mut sibling = files[4].clone();
        sibling.name = files[0].name.clone(); // Same name, different ID, unselected.
        let mut replacement = files[1].clone();
        replacement.persistent = Some("replacement".into());
        let mut listings = 0;
        let rows = vec![sibling.clone(), files[3].clone(), replacement.clone(), files[2].clone()];
        let reply = delete_batch(
            &parent,
            files[..4].to_vec(),
            &mut p,
            |o| {
                ensure!(o != &files[1], "Changed");
                Ok(())
            },
            |o, _| {
                assert!(o == &parent);
                listings += 1;
                Ok(rows.iter().map(|o| o.id.clone()).collect())
            },
            |items, _| {
                assert!(items == [&files[0], &files[2], &files[3]]);
                // The last file is reported as successful but is still present.
                Ok(vec![None, Some("Denied".into()), None])
            },
        )
        .unwrap();
        let Reply::Deleted {
            remaining, unverified,
            deleted,
            failed,
        } = reply
        else {
            panic!()
        };
        assert_eq!((listings, deleted, failed.len()), (1, 1, 3));
        assert!(rows.iter().all(|o| o.still_present(&remaining)));
        assert_eq!(unverified, 1);
        assert!(failed[0].0 == files[1] && failed[0].1 == "Changed");
        assert!(failed[1].0 == files[2] && failed[1].1 == "Denied");
        assert!(failed[2].0 == files[3] && failed[2].1.contains("did not confirm"));
        assert_eq!(failed_delete_indices(&rows, &failed), [1, 3]);
    }

    #[test]
    fn portable_delete_checks_whole_selection_and_allows_only_one_empty_folder() {
        let (parent, files, mut p) = deletion_fixture(DELETE_BATCH_SIZE + 1);
        let mut folder = files[0].clone();
        folder.folder = true;
        let mut other = files[1].clone();
        other.parent = "other".into();
        for invalid in [folder.clone(), parent.clone(), files[1].clone(), other] {
            let mut selection = files.clone();
            *selection.last_mut().unwrap() = invalid;
            assert!(delete_batch(
                &parent,
                selection,
                &mut p,
                |_| Ok(()),
                |_, _| panic!(),
                |_, _| panic!()
            )
            .is_err());
        }
        let blocked = delete_batch(
            &parent,
            vec![folder.clone()],
            &mut p,
            |_| Ok(()),
            |o, _| {
                if o == &folder {
                    Ok(files.iter().map(|o| o.id.clone()).collect())
                } else {
                    assert!(o == &parent);
                    Ok(HashSet::from([folder.id.clone()]))
                }
            },
            |_, _| panic!("nonempty folder submitted"),
        )
        .unwrap();
        let Reply::Deleted {
            deleted,
            remaining, failed, ..
        } = blocked
        else {
            panic!()
        };
        assert_eq!(deleted, 0);
        assert!(folder.still_present(&remaining));
        assert_eq!(failed_delete_indices(std::slice::from_ref(&folder), &failed), [0]);
        assert!(failed[0].1.contains("empty folders"));
        let reply = delete_batch(
            &parent,
            vec![folder.clone()],
            &mut p,
            |_| Ok(()),
            |_, _| Ok(HashSet::new()),
            |items, _| {
                assert!(items == [&folder]);
                Ok(vec![None])
            },
        )
        .unwrap();
        assert!(
            matches!(reply, Reply::Deleted { deleted: 1, failed, remaining, unverified: 0 } if failed.is_empty() && remaining.is_empty())
        );
    }

    #[test]
    fn portable_delete_each_id_once_and_no_retry_after_uncertain_submission() {
        let (parent, files, mut p) = deletion_fixture(DELETE_BATCH_SIZE * 2 + 1);
        for uncertain in [false, true] {
            let mut submitted = Vec::new();
            let reply = delete_batch(
                &parent,
                files.clone(),
                &mut p,
                |_| Ok(()),
                |_, _| {
                    Ok(if uncertain {
                        files[DELETE_BATCH_SIZE..].iter().map(|o| o.id.clone()).collect()
                    } else {
                        HashSet::new()
                    })
                },
                |items, _| {
                    assert!(items.len() <= DELETE_BATCH_SIZE);
                    submitted.extend(items.iter().map(|o| o.id.clone()));
                    if uncertain && submitted.len() > DELETE_BATCH_SIZE {
                        anyhow::bail!("Transport failed")
                    }
                    Ok(vec![None; items.len()])
                },
            )
            .unwrap();
            let Reply::Deleted {
                deleted, failed, unverified, ..
            } = reply
            else {
                panic!()
            };
            let n = if uncertain {
                DELETE_BATCH_SIZE * 2
            } else {
                files.len()
            };
            assert!(submitted.iter().eq(files[..n].iter().map(|o| &o.id)));
            assert_eq!(deleted + failed.len(), files.len());
            if uncertain {
                assert_eq!(deleted, DELETE_BATCH_SIZE);
                assert_eq!(unverified, DELETE_BATCH_SIZE);
                assert!(failed.last().unwrap().1.contains("Not attempted"));
            } else {
                assert_eq!(deleted, files.len());
            }
        }
    }

    #[test]
    fn portable_delete_disconnect_after_ack_is_not_a_verified_empty_parent() {
        let (parent, files, mut p) = deletion_fixture(4);
        let calls = std::cell::Cell::new(0);
        let mut submissions = 0;
        let result = delete_batch(&parent, files, &mut p, |o| {
            if o == &parent {
                calls.set(calls.get()+1);
                ensure!(calls.get() < 3, "Disconnected");
            }
            Ok(())
        }, |_, _| Ok(HashSet::new()), |items, _| {
            submissions += 1;
            Ok(vec![None; items.len()])
        });
        assert!(result.is_err());
        assert_eq!(submissions, 1);
    }

    #[test]
    fn portable_delete_retirement_blocks_further_submissions_and_stale_results() {
        for during_check in [false, true] {
            let (parent, files, mut p) = deletion_fixture(DELETE_BATCH_SIZE + 1);
            let stop = p.stop.clone();
            let mut calls = 0;
            let result = delete_batch(
                &parent,
                files,
                &mut p,
                |o| {
                    if during_check && !o.folder {
                        stop.store(true, Ordering::Release);
                    }
                    Ok(())
                },
                |_, _| panic!("retired session refreshed"),
                |items, _| {
                    calls += 1;
                    stop.store(true, Ordering::Release);
                    Ok(vec![None; items.len()])
                },
            );
            assert!(result.is_err());
            assert_eq!(calls, usize::from(!during_check));
        }
    }

    #[test]
    fn portable_totals_need_complete_storage_info_and_same_interface() {
        let mut phone = Device::new("USB-A".into(), "Phone".into());
        let internal = storage("internal", Some(100), Some(0));
        let card = storage("card", Some(80), Some(5));
        phone.update_storage(&[internal.clone(), card]);
        assert_eq!((phone.capacity, phone.free), (Some(180), Some(5)));
        let mut namesake = Device::new("USB-B".into(), "Phone".into());
        namesake.retain_storage_from(&phone);
        assert!(namesake.storages.is_empty());
        let mut refresh = Device::new("usb-a".into(), "New name".into());
        refresh.retain_storage_from(&phone);
        assert_eq!((refresh.capacity, refresh.free), (Some(180), Some(5)));
        phone.update_storage(&[internal.clone(), storage("card", Some(80), Some(81))]);
        assert_eq!((phone.capacity, phone.free), (Some(180), None));
        phone.update_storage(&[internal.clone(), storage("card", None, Some(u64::MAX))]);
        assert_eq!((phone.capacity, phone.free), (None, None));
        phone.update_storage(&[internal, storage("card", Some(u64::MAX - 1), Some(42))]);
        assert_eq!(phone.capacity, None);
        phone.update_storage(&[]);
        assert_eq!((phone.capacity, phone.free), (None, None));
    }

    #[test]
    fn portable_identity_and_metadata_guard_mutations() {
        let mut row = storage("internal", Some(100), Some(50));
        let mut refreshed = row.clone();
        refreshed.free = Some(49);
        assert!(row.unchanged(&refreshed));
        refreshed.persistent = Some("replacement".into());
        assert!(!row.same_object(&refreshed));
        row.folder = false;
        row.storage = false;
        row.size = Some(100);
        let mut changed = row.clone();
        changed.modified = Some(UNIX_EPOCH);
        assert!(row.same_object(&changed));
        assert!(!row.unchanged(&changed));
        changed.parent = "different".into();
        assert!(!row.same_object(&changed));
    }

    #[test]
    fn portable_file_time_preserves_subsecond_and_pre_epoch_values() {
        assert_eq!(file_time(0), None);
        assert_eq!(file_time(u64::MAX), None);
        let epoch = 116_444_736_000_000_000;
        assert_eq!(file_time(epoch), Some(UNIX_EPOCH));
        assert_eq!(
            file_time(epoch - 1),
            UNIX_EPOCH.checked_sub(Duration::from_nanos(100))
        );
        assert_eq!(
            file_time(epoch + 10_000_001),
            UNIX_EPOCH.checked_add(Duration::new(1, 100))
        );
    }

    #[test]
    fn portable_names_are_single_windows_components() {
        for n in [
            "",
            "..",
            "D:\\root",
            "a/b",
            "x:y",
            "CON.txt",
            "com1",
            "lpt2.txt",
            "trailing.",
            "a\0b",
        ] {
            assert!(valid_name(n).is_err(), "{n}");
        }
        for n in ["Internal storage", "写真.jpg", "hello world.txt"] {
            assert!(valid_name(n).is_ok());
        }
    }
    #[test]
    fn real_wpd_manager_enumerates_without_writes() {
        println!("portable devices reported: {}", devices().unwrap().len());
    }
    #[test]
    fn portable_quick_view_stages_one_bounded_file_and_cleans_up() {
        use windows::Win32::System::Com::{StructuredStorage::CreateStreamOnHGlobal, STREAM_SEEK_SET};
        assert_eq!(preview_filename(r"..\Photos\CON.heic"), "preview.heic");
        assert_eq!(preview_filename("clip.jpg:stream"), "preview.bin");
        assert_eq!(preview_filename(".."), "preview.bin");
        let _com = Apartment::enter().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let mut progress = Progress::new(stop.clone(), |_, _| {});
        let bytes = b"test payload";
        let stream = unsafe {
            let stream = CreateStreamOnHGlobal(Default::default(), true).unwrap();
            stream.Write(bytes.as_ptr().cast(), bytes.len() as u32, None).ok().unwrap();
            stream.Seek(0, STREAM_SEEK_SET, None).unwrap();
            stream
        };
        for n in [0, QUICK_VIEW_LIMIT + 1] {
            assert!(stage_preview(&stream, "test.png", n, &mut progress).is_err());
        }
        let (dir, path) = stage_preview(&stream, "写真:12.PNG", bytes.len() as u64, &mut progress).unwrap();
        assert_eq!(path, dir.path().join("preview.PNG"));
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        drop(dir);
        assert!(!path.exists());
        assert!(stage_preview(&stream, "x.jpg", 1, &mut progress).is_err());
        stop.store(true, Ordering::Release);
        assert!(stage_preview(&stream, "x.jpg", 1, &mut progress).is_err());
    }
    #[test]
    fn stream_roundtrip_cancellation_and_short_read() {
        use windows::Win32::System::Com::{
            StructuredStorage::CreateStreamOnHGlobal, STREAM_SEEK_SET,
        };
        let _com = Apartment::enter().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let mut p = Progress::new(stop.clone(), |_, _| {});
        let bytes = vec![73u8; 512000];
        unsafe {
            let stream = CreateStreamOnHGlobal(Default::default(), true).unwrap();
            stream
                .Write(bytes.as_ptr().cast(), bytes.len() as u32, None)
                .ok()
                .unwrap();
            stream.Seek(0, STREAM_SEEK_SET, None).unwrap();
            let mut result = vec![];
            receive(&stream, bytes.len() as u64, &mut p, true, |buf| {
                result.extend_from_slice(buf);
                Ok(())
            })
            .unwrap();
            assert_eq!(result, bytes);
            assert!(receive(&stream, 1, &mut p, true, |_| Ok(())).is_err());
            stream.Seek(0, STREAM_SEEK_SET, None).unwrap();
            assert!(receive(&stream, bytes.len() as u64, &mut p, true, |_| {
                stop.store(true, Ordering::Release);
                Ok(())
            })
            .is_err());
        }
    }
}
