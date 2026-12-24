//! The transient Shell registration is also its document and view. There is
//! no navigation or scripting surface here. Only SelectItem reaches FLDR.
use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr::null_mut;
use windows::core::{
    implement, IUnknownImpl, Interface, Ref, Result, BOOL, BSTR, GUID, HRESULT, PCWSTR,
};
use windows::Win32::Foundation::{
    DISP_E_BADINDEX, DISP_E_MEMBERNOTFOUND, DISP_E_UNKNOWNNAME, E_NOINTERFACE, E_NOTIMPL,
    E_POINTER, E_UNEXPECTED, HWND, LPARAM, RECT, SHANDLE_PTR, S_FALSE, VARIANT_BOOL, VARIANT_FALSE,
    VARIANT_TRUE,
};
use windows::Win32::System::Com::{
    IDispatch, IDispatch_Impl, IServiceProvider, IServiceProvider_Impl, ITypeInfo, DISPATCH_FLAGS,
    DISPPARAMS, EXCEPINFO,
};
use windows::Win32::System::Ole::IOleWindow_Impl;
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Controls::LPFNSVADDPROPSHEETPAGE;
use windows::Win32::UI::Shell::{
    Common::ITEMIDLIST, IShellBrowser, IShellView, IShellView_Impl, IWebBrowserApp,
    IWebBrowserApp_Impl, IWebBrowser_Impl, _SVGIO, FOLDERSETTINGS,
};
use windows::Win32::UI::WindowsAndMessaging::MSG;

// The window, callback and parent PIDL belong to the registration STA.
// Other apartments must marshal calls to its message pump.
#[implement(IWebBrowserApp, IServiceProvider, IShellView, Agile = false)]
struct FolderView {
    window: HWND,
    select: Box<dyn Fn(*const ITEMIDLIST, u32) -> Result<()>>,
}

pub(super) fn dispatch(
    hwnd: HWND,
    handler: impl Fn(*const ITEMIDLIST, u32) -> Result<()> + 'static,
) -> IDispatch {
    let browser: IWebBrowserApp = FolderView {
        window: hwnd,
        select: Box::new(handler),
    }
    .into();
    browser.into()
}

impl IServiceProvider_Impl for FolderView_Impl {
    fn QueryService(&self, _: *const GUID, iid: *const GUID, out: *mut *mut c_void) -> Result<()> {
        if out.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: COM supplies a writable out parameter. QueryInterface adds
        // the caller's reference only for an interface of this very object.
        unsafe {
            out.write(null_mut());
            if iid.is_null() {
                return Err(E_POINTER.into());
            }
            self.to_interface::<IWebBrowserApp>().query(iid, out).ok()
        }
    }
}

impl IOleWindow_Impl for FolderView_Impl {
    fn GetWindow(&self) -> Result<HWND> {
        Ok(self.window)
    }

    fn ContextSensitiveHelp(&self, _: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
}

impl IShellView_Impl for FolderView_Impl {
    fn SelectItem(&self, child: *const ITEMIDLIST, flags: u32) -> Result<()> {
        if child.is_null() {
            // The Shell can request a deselection without naming an item.
            return Ok(());
        }
        // The borrowed PIDL expires with this call. The callback can enqueue
        // an owned path and must also tolerate same-apartment reentry.
        catch_unwind(AssertUnwindSafe(|| (self.select)(child, flags)))
            .unwrap_or_else(|_| Err(E_UNEXPECTED.into()))
    }

    fn GetItemObject(&self, _: &_SVGIO, _: *const GUID, out: *mut *mut c_void) -> Result<()> {
        if out.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: COM supplies a writable out parameter.
        unsafe { out.write(null_mut()) };
        Err(E_NOINTERFACE.into())
    }

    fn TranslateAccelerator(&self, _: *const MSG) -> HRESULT {
        S_FALSE
    }

    fn EnableModeless(&self, _: BOOL) -> Result<()> {
        Ok(())
    }

    fn UIActivate(&self, _: u32) -> Result<()> {
        Ok(())
    }

    fn Refresh(&self) -> Result<()> {
        Ok(())
    }

    fn CreateViewWindow(
        &self,
        _: Ref<'_, IShellView>,
        _: *const FOLDERSETTINGS,
        _: Ref<'_, IShellBrowser>,
        _: *const RECT,
    ) -> Result<HWND> {
        Err(E_NOTIMPL.into())
    }

    fn DestroyViewWindow(&self) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn GetCurrentInfo(&self) -> Result<FOLDERSETTINGS> {
        Ok(FOLDERSETTINGS::default())
    }

    fn AddPropertySheetPages(&self, _: u32, _: LPFNSVADDPROPSHEETPAGE, _: LPARAM) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn SaveViewState(&self) -> Result<()> {
        Ok(())
    }
}

impl IDispatch_Impl for FolderView_Impl {
    fn GetTypeInfoCount(&self) -> Result<u32> {
        Ok(0)
    }

    fn GetTypeInfo(&self, _: u32, _: u32) -> Result<ITypeInfo> {
        Err(DISP_E_BADINDEX.into())
    }

    fn GetIDsOfNames(
        &self,
        _: *const GUID,
        _: *const PCWSTR,
        _: u32,
        _: u32,
        _: *mut i32,
    ) -> Result<()> {
        Err(DISP_E_UNKNOWNNAME.into())
    }

    fn Invoke(
        &self,
        _: i32,
        _: *const GUID,
        _: u32,
        _: DISPATCH_FLAGS,
        _: *const DISPPARAMS,
        _: *mut VARIANT,
        _: *mut EXCEPINFO,
        _: *mut u32,
    ) -> Result<()> {
        Err(DISP_E_MEMBERNOTFOUND.into())
    }
}

// All browser controls are unavailable, including navigation and Quit.
macro_rules! unsupported {
    ($($method:ident($($arg:ty),*);)*) => {
        $(fn $method(&self $(, _: $arg)*) -> Result<()> { Err(E_NOTIMPL.into()) })*
    };
}

impl IWebBrowser_Impl for FolderView_Impl {
    unsupported! {
        GoBack();
        GoForward();
        GoHome();
        GoSearch();
        Navigate(&BSTR, *const VARIANT, *const VARIANT, *const VARIANT, *const VARIANT);
        Refresh();
        Refresh2(*const VARIANT);
        Stop();
        SetLeft(i32);
        SetTop(i32);
        SetWidth(i32);
        SetHeight(i32);
    }

    fn Document(&self) -> Result<IDispatch> {
        Ok(self.to_interface::<IWebBrowserApp>().into())
    }

    fn Application(&self) -> Result<IDispatch> {
        self.Document()
    }

    fn Parent(&self) -> Result<IDispatch> {
        self.Document()
    }

    fn Container(&self) -> Result<IDispatch> {
        self.Document()
    }

    fn TopLevelContainer(&self) -> Result<VARIANT_BOOL> {
        Ok(VARIANT_TRUE)
    }

    fn Type(&self) -> Result<BSTR> {
        self.Name()
    }

    fn Left(&self) -> Result<i32> {
        Ok(0)
    }

    fn Top(&self) -> Result<i32> {
        Ok(0)
    }

    fn Width(&self) -> Result<i32> {
        Ok(0)
    }

    fn Height(&self) -> Result<i32> {
        Ok(0)
    }

    fn LocationName(&self) -> Result<BSTR> {
        Ok(BSTR::new())
    }

    fn LocationURL(&self) -> Result<BSTR> {
        Ok(BSTR::new())
    }

    fn Busy(&self) -> Result<VARIANT_BOOL> {
        Ok(VARIANT_FALSE)
    }
}

impl IWebBrowserApp_Impl for FolderView_Impl {
    unsupported! {
        Quit();
        ClientToWindow(*mut i32, *mut i32);
        PutProperty(&BSTR, &VARIANT);
        SetVisible(VARIANT_BOOL);
        SetStatusBar(VARIANT_BOOL);
        SetStatusText(&BSTR);
        SetToolBar(i32);
        SetMenuBar(VARIANT_BOOL);
        SetFullScreen(VARIANT_BOOL);
    }

    fn GetProperty(&self, _: &BSTR) -> Result<VARIANT> {
        Err(E_NOTIMPL.into())
    }

    fn Name(&self) -> Result<BSTR> {
        Ok(BSTR::from("FLDR"))
    }

    fn HWND(&self) -> Result<SHANDLE_PTR> {
        Ok(SHANDLE_PTR(self.window.0 as isize))
    }

    fn FullName(&self) -> Result<BSTR> {
        Err(E_NOTIMPL.into())
    }

    fn Path(&self) -> Result<BSTR> {
        Err(E_NOTIMPL.into())
    }

    fn Visible(&self) -> Result<VARIANT_BOOL> {
        Ok(VARIANT_FALSE)
    }

    fn StatusBar(&self) -> Result<VARIANT_BOOL> {
        Ok(VARIANT_FALSE)
    }

    fn StatusText(&self) -> Result<BSTR> {
        Ok(BSTR::new())
    }

    fn ToolBar(&self) -> Result<i32> {
        Ok(0)
    }

    fn MenuBar(&self) -> Result<VARIANT_BOOL> {
        Ok(VARIANT_FALSE)
    }

    fn FullScreen(&self) -> Result<VARIANT_BOOL> {
        Ok(VARIANT_FALSE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, rc::Rc};
    use windows::Win32::System::Com::IAgileObject;
    use windows::Win32::UI::Shell::SVSI_SELECT;

    #[test]
    fn shell_document_exposes_the_sta_view_and_forwards_the_borrowed_child() -> Result<()> {
        let calls = Rc::new(Cell::new(None));
        let seen = calls.clone();
        let hwnd = HWND(42isize as *mut c_void);
        let object = dispatch(hwnd, move |item, flags| {
            seen.set(Some((item, flags)));
            Ok(())
        });
        assert!(object.cast::<IAgileObject>().is_err());
        let browser = object.cast::<IWebBrowserApp>()?;
        let child = ITEMIDLIST::default();
        let flags = SVSI_SELECT.0 as u32;
        // SAFETY: This uses only our local COM object and a borrowed marker.
        // No Shell registration, file access or actual HWND is required.
        unsafe {
            assert_eq!(browser.HWND()?.0, 42);
            let document = browser.Document()?;
            let services = document.cast::<IServiceProvider>()?;
            let view: IShellView = services.QueryService(&IShellView::IID)?;
            assert_eq!(view.GetWindow()?, hwnd);
            view.SelectItem(std::ptr::null(), 0)?;
            assert!(calls.get().is_none());
            view.SelectItem(&child, flags)?;
            assert_eq!(calls.get(), Some((std::ptr::from_ref(&child), flags)));
            assert_eq!(browser.Quit().unwrap_err().code(), E_NOTIMPL);
        }
        Ok(())
    }
}
