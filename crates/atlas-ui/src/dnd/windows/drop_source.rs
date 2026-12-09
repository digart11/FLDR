//! `IDropSource` implementation — Atlas drag-out source.
//!
//! Drives the OLE loop until the initiating button is released or Escape is pressed.
#![allow(unsafe_code)]
// reason: COM interface implementation requires unsafe.

use windows::core::{implement, BOOL, HRESULT};
use windows::Win32::Foundation::{
    DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, S_OK,
};
use windows::Win32::System::Ole::{IDropSource, IDropSource_Impl, DROPEFFECT};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MK_RBUTTON, MODIFIERKEYS_FLAGS};

/// Atlas `IDropSource`, tied to the button that started the drag.
#[implement(IDropSource)]
pub struct AtlasDropSource {
    pub right_button: bool,
}

impl IDropSource_Impl for AtlasDropSource_Impl {
    fn QueryContinueDrag(&self, fescapepressed: BOOL, grfkeystate: MODIFIERKEYS_FLAGS) -> HRESULT {
        if fescapepressed.as_bool() {
            return DRAGDROP_S_CANCEL;
        }
        let (button, other) = if self.right_button { (MK_RBUTTON, MK_LBUTTON) } else { (MK_LBUTTON, MK_RBUTTON) };
        if self.right_button && grfkeystate.contains(other) {
            return DRAGDROP_S_CANCEL;
        }
        if !grfkeystate.contains(button) {
            DRAGDROP_S_DROP
        } else {
            S_OK
        }
    }

    fn GiveFeedback(&self, _dweffect: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}
