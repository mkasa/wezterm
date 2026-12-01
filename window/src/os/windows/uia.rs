//! A minimal UI Automation provider.
//!
//! The terminal is drawn by us onto a single HWND, so without this the
//! window looks like an empty frame to UI Automation clients.  Dictation
//! and other text-injection tools ask UIA whether the focused element is
//! an editable text field before they will insert anything, and conclude
//! that there is nowhere to type.
//!
//! We expose the smallest tree that answers that question truthfully:
//!
//! ```text
//! Window (the HWND; properties come from the system's host provider)
//!   └─ Edit "Terminal" (keyboard focusable, not read-only)
//! ```
//!
//! No terminal contents are exposed: the Edit element reports an empty
//! value and has no text pattern.

// The UI Automation API's own names are used for its methods and constants
#![allow(non_snake_case, non_upper_case_globals)]

use std::ffi::c_void;
use winapi::shared::minwindef::{LPARAM, LRESULT, WPARAM};
use winapi::shared::windef::{HWND, POINT, RECT};
use winapi::um::winuser::{
    ClientToScreen, GetClientRect, GetGUIThreadInfo, GetWindowThreadProcessId, GUITHREADINFO,
};
use windows_058::Win32::Foundation as wf;
use windows_058::Win32::System::Com::SAFEARRAY;
use windows_058::Win32::System::Ole::{SafeArrayCreateVector, SafeArrayPutElement};
use windows_058::Win32::System::Variant::VT_I4;
use windows_058::Win32::UI::Accessibility::*;
use windows_core::{implement, Error, IUnknown, Interface, Result, BSTR, PCWSTR, VARIANT};

/// Runtime id of the terminal element, unique within the window
const TERMINAL_ELEMENT_ID: i32 = 1;

/// The value to return from a provider method whose result is "nothing":
/// a success HRESULT with a null out parameter.
fn nothing() -> Error {
    Error::empty()
}

fn to_hwnd(hwnd: isize) -> wf::HWND {
    wf::HWND(hwnd as *mut c_void)
}

fn has_keyboard_focus(hwnd: isize) -> bool {
    // Providers can be called from threads other than the one that owns
    // the window, so ask about the owning thread explicitly rather than
    // using GetFocus.
    unsafe {
        let hwnd = hwnd as HWND;
        let thread = GetWindowThreadProcessId(hwnd, std::ptr::null_mut());
        let mut info: GUITHREADINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
        GetGUIThreadInfo(thread, &mut info) != 0 && info.hwndFocus == hwnd
    }
}

fn client_rect_on_screen(hwnd: isize) -> UiaRect {
    unsafe {
        let hwnd = hwnd as HWND;
        let mut rect: RECT = std::mem::zeroed();
        let mut origin = POINT { x: 0, y: 0 };
        if GetClientRect(hwnd, &mut rect) == 0 || ClientToScreen(hwnd, &mut origin) == 0 {
            return UiaRect::default();
        }
        UiaRect {
            left: origin.x as f64,
            top: origin.y as f64,
            width: (rect.right - rect.left) as f64,
            height: (rect.bottom - rect.top) as f64,
        }
    }
}

/// The provider for the window itself.  It overrides nothing about the
/// window; it exists to parent the terminal element and to direct focus
/// queries to it.
#[implement(
    IRawElementProviderSimple,
    IRawElementProviderFragment,
    IRawElementProviderFragmentRoot
)]
struct WindowProvider {
    hwnd: isize,
}

impl IRawElementProviderSimple_Impl for WindowProvider_Impl {
    fn ProviderOptions(&self) -> Result<ProviderOptions> {
        Ok(ProviderOptions_ServerSideProvider)
    }

    fn GetPatternProvider(&self, _patternid: UIA_PATTERN_ID) -> Result<IUnknown> {
        Err(nothing())
    }

    fn GetPropertyValue(&self, _propertyid: UIA_PROPERTY_ID) -> Result<VARIANT> {
        // Empty means "ask the host provider", which knows the window's
        // title, class and so on.
        Ok(VARIANT::default())
    }

    fn HostRawElementProvider(&self) -> Result<IRawElementProviderSimple> {
        unsafe { UiaHostProviderFromHwnd(to_hwnd(self.hwnd)) }
    }
}

impl IRawElementProviderFragment_Impl for WindowProvider_Impl {
    fn Navigate(&self, direction: NavigateDirection) -> Result<IRawElementProviderFragment> {
        if direction == NavigateDirection_FirstChild || direction == NavigateDirection_LastChild {
            Ok(TerminalProvider { hwnd: self.hwnd }.into())
        } else {
            Err(nothing())
        }
    }

    fn GetRuntimeId(&self) -> Result<*mut SAFEARRAY> {
        // The host provider supplies the runtime id for an HWND
        Ok(std::ptr::null_mut())
    }

    fn BoundingRectangle(&self) -> Result<UiaRect> {
        // Likewise supplied by the host provider
        Ok(UiaRect::default())
    }

    fn GetEmbeddedFragmentRoots(&self) -> Result<*mut SAFEARRAY> {
        Ok(std::ptr::null_mut())
    }

    fn SetFocus(&self) -> Result<()> {
        Ok(())
    }

    fn FragmentRoot(&self) -> Result<IRawElementProviderFragmentRoot> {
        Ok(WindowProvider { hwnd: self.hwnd }.into())
    }
}

impl IRawElementProviderFragmentRoot_Impl for WindowProvider_Impl {
    fn ElementProviderFromPoint(&self, _x: f64, _y: f64) -> Result<IRawElementProviderFragment> {
        Ok(TerminalProvider { hwnd: self.hwnd }.into())
    }

    fn GetFocus(&self) -> Result<IRawElementProviderFragment> {
        Ok(TerminalProvider { hwnd: self.hwnd }.into())
    }
}

/// The terminal area, presented as an editable text field
#[implement(IRawElementProviderSimple, IRawElementProviderFragment, IValueProvider)]
struct TerminalProvider {
    hwnd: isize,
}

impl IRawElementProviderSimple_Impl for TerminalProvider_Impl {
    fn ProviderOptions(&self) -> Result<ProviderOptions> {
        Ok(ProviderOptions_ServerSideProvider)
    }

    fn GetPatternProvider(&self, patternid: UIA_PATTERN_ID) -> Result<IUnknown> {
        if patternid == UIA_ValuePatternId {
            let value: IValueProvider = TerminalProvider { hwnd: self.hwnd }.into();
            value.cast()
        } else {
            Err(nothing())
        }
    }

    fn GetPropertyValue(&self, propertyid: UIA_PROPERTY_ID) -> Result<VARIANT> {
        Ok(match propertyid {
            UIA_ControlTypePropertyId => VARIANT::from(UIA_EditControlTypeId.0),
            UIA_NamePropertyId => VARIANT::from("Terminal"),
            UIA_LocalizedControlTypePropertyId => VARIANT::from("terminal"),
            UIA_AutomationIdPropertyId => VARIANT::from("terminal"),
            UIA_ClassNamePropertyId => VARIANT::from("WezTermTerminal"),
            UIA_FrameworkIdPropertyId => VARIANT::from("WezTerm"),
            UIA_IsKeyboardFocusablePropertyId
            | UIA_IsEnabledPropertyId
            | UIA_IsControlElementPropertyId
            | UIA_IsContentElementPropertyId => VARIANT::from(true),
            UIA_IsPasswordPropertyId | UIA_IsOffscreenPropertyId => VARIANT::from(false),
            UIA_HasKeyboardFocusPropertyId => VARIANT::from(has_keyboard_focus(self.hwnd)),
            _ => VARIANT::default(),
        })
    }

    fn HostRawElementProvider(&self) -> Result<IRawElementProviderSimple> {
        // This element has no HWND of its own
        Err(nothing())
    }
}

impl IRawElementProviderFragment_Impl for TerminalProvider_Impl {
    fn Navigate(&self, direction: NavigateDirection) -> Result<IRawElementProviderFragment> {
        if direction == NavigateDirection_Parent {
            Ok(WindowProvider { hwnd: self.hwnd }.into())
        } else {
            Err(nothing())
        }
    }

    fn GetRuntimeId(&self) -> Result<*mut SAFEARRAY> {
        unsafe {
            let ids = [UiaAppendRuntimeId as i32, TERMINAL_ELEMENT_ID];
            let array = SafeArrayCreateVector(VT_I4, 0, ids.len() as u32);
            if array.is_null() {
                return Err(wf::E_OUTOFMEMORY.into());
            }
            for (idx, id) in ids.iter().enumerate() {
                let idx = idx as i32;
                SafeArrayPutElement(array, &idx, id as *const i32 as *const c_void)?;
            }
            Ok(array)
        }
    }

    fn BoundingRectangle(&self) -> Result<UiaRect> {
        Ok(client_rect_on_screen(self.hwnd))
    }

    fn GetEmbeddedFragmentRoots(&self) -> Result<*mut SAFEARRAY> {
        Ok(std::ptr::null_mut())
    }

    fn SetFocus(&self) -> Result<()> {
        Ok(())
    }

    fn FragmentRoot(&self) -> Result<IRawElementProviderFragmentRoot> {
        Ok(WindowProvider { hwnd: self.hwnd }.into())
    }
}

impl IValueProvider_Impl for TerminalProvider_Impl {
    fn SetValue(&self, _val: &PCWSTR) -> Result<()> {
        // Text reaches the terminal through keyboard input and paste
        Err(wf::E_NOTIMPL.into())
    }

    fn Value(&self) -> Result<BSTR> {
        Ok(BSTR::new())
    }

    fn IsReadOnly(&self) -> Result<wf::BOOL> {
        Ok(wf::FALSE)
    }
}

/// Handles WM_GETOBJECT.  Returns None for requests that aren't for the
/// UI Automation root object so that the default handling applies.
pub(crate) unsafe fn wm_getobject(hwnd: HWND, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
    // The object id is a 32-bit value; it must be compared as one
    if lparam as i32 != UiaRootObjectId {
        return None;
    }
    let provider: IRawElementProviderSimple = WindowProvider {
        hwnd: hwnd as isize,
    }
    .into();
    let result = UiaReturnRawElementProvider(
        to_hwnd(hwnd as isize),
        wf::WPARAM(wparam),
        wf::LPARAM(lparam),
        &provider,
    );
    Some(result.0)
}

/// Tell listening clients that focus is now on the terminal element.
/// Call this when the window gains keyboard focus.
pub(crate) unsafe fn notify_focused(hwnd: HWND) {
    if !UiaClientsAreListening().as_bool() {
        return;
    }
    let provider: IRawElementProviderSimple = TerminalProvider {
        hwnd: hwnd as isize,
    }
    .into();
    if let Err(err) = UiaRaiseAutomationEvent(&provider, UIA_AutomationFocusChangedEventId) {
        log::trace!("UiaRaiseAutomationEvent failed: {err:#}");
    }
}

/// Release the providers that UI Automation holds for this window.
/// Call this when the window is being destroyed.
pub(crate) unsafe fn disconnect(hwnd: HWND) {
    UiaReturnRawElementProvider(
        to_hwnd(hwnd as isize),
        wf::WPARAM(0),
        wf::LPARAM(0),
        None::<&IRawElementProviderSimple>,
    );
}
