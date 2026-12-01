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
//! Those same tools read the text around the cursor to decide how to
//! phrase and punctuate what they insert.  The application can register
//! a source of text for a window with `set_text_source`; the Edit element
//! then reports that text as its value and through the text pattern.
//! Without a source the element reports empty text.
//!
//! Provider methods may be called on threads other than the one that owns
//! the window, so nothing here touches the window's own state.

// The UI Automation API's own names are used for its methods and constants
#![allow(non_snake_case, non_upper_case_globals)]

use lazy_static::lazy_static;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, Mutex};
use winapi::shared::minwindef::{LPARAM, LRESULT, WPARAM};
use winapi::shared::windef::{HWND, POINT, RECT};
use winapi::um::winuser::{
    ClientToScreen, GetClientRect, GetGUIThreadInfo, GetWindowThreadProcessId, GUITHREADINFO,
};
use windows_058::Win32::Foundation as wf;
use windows_058::Win32::System::Com::SAFEARRAY;
use windows_058::Win32::System::Ole::{SafeArrayCreateVector, SafeArrayPutElement};
use windows_058::Win32::System::Variant::{VARENUM, VT_I4, VT_R8, VT_UNKNOWN};
use windows_058::Win32::UI::Accessibility::*;
use windows_core::{implement, AsImpl, Error, IUnknown, Interface, Result, BSTR, PCWSTR, VARIANT};

/// The text that a window presents to accessibility clients
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccessibleText {
    pub text: String,
    /// The position of the cursor, as a byte offset into `text`
    pub cursor: usize,
}

/// Produces the current text for a window.  It may be called from any
/// thread.  Returning None is equivalent to returning empty text.
pub type AccessibleTextSource = Arc<dyn Fn() -> Option<AccessibleText> + Send + Sync>;

lazy_static! {
    static ref TEXT_SOURCES: Mutex<HashMap<isize, AccessibleTextSource>> =
        Mutex::new(HashMap::new());
}

/// Register the source of text for a window, replacing any earlier one.
/// It is removed when the window is destroyed.
pub(crate) fn set_text_source(hwnd: HWND, source: AccessibleTextSource) {
    TEXT_SOURCES.lock().unwrap().insert(hwnd as isize, source);
}

/// The text of a window at one moment, in the UTF-16 code units that
/// UI Automation measures text in.
struct Snapshot {
    text: Arc<Vec<u16>>,
    cursor: usize,
}

impl Snapshot {
    fn new(source: AccessibleText) -> Self {
        let mut cursor = source.cursor.min(source.text.len());
        while !source.text.is_char_boundary(cursor) {
            cursor -= 1;
        }
        Self {
            cursor: source.text[..cursor].encode_utf16().count(),
            text: Arc::new(source.text.encode_utf16().collect()),
        }
    }

    fn of_window(hwnd: isize) -> Self {
        // Don't hold the lock while calling the source
        let source = TEXT_SOURCES.lock().unwrap().get(&hwnd).cloned();
        Self::new(source.and_then(|source| source()).unwrap_or_default())
    }

    fn range(&self, hwnd: isize, start: usize, end: usize) -> ITextRangeProvider {
        TextRange {
            hwnd,
            text: Arc::clone(&self.text),
            span: Mutex::new((start, end)),
        }
        .into()
    }

    fn caret_range(&self, hwnd: isize) -> ITextRangeProvider {
        self.range(hwnd, self.cursor, self.cursor)
    }

    fn document_range(&self, hwnd: isize) -> ITextRangeProvider {
        self.range(hwnd, 0, self.text.len())
    }
}

fn bstr(text: &[u16]) -> Result<BSTR> {
    BSTR::from_wide(text)
}

unsafe fn empty_array(element_type: VARENUM) -> Result<*mut SAFEARRAY> {
    let array = SafeArrayCreateVector(element_type, 0, 0);
    if array.is_null() {
        return Err(wf::E_OUTOFMEMORY.into());
    }
    Ok(array)
}

/// Makes an array holding a single text range
unsafe fn array_of_range(range: ITextRangeProvider) -> Result<*mut SAFEARRAY> {
    let array = SafeArrayCreateVector(VT_UNKNOWN, 0, 1);
    if array.is_null() {
        return Err(wf::E_OUTOFMEMORY.into());
    }
    // For VT_UNKNOWN the element is the interface pointer itself, and the
    // array takes its own reference to it.
    let idx = 0i32;
    SafeArrayPutElement(array, &idx, range.as_raw())?;
    Ok(array)
}

fn is_space(unit: u16) -> bool {
    char::from_u32(unit as u32).map_or(false, char::is_whitespace)
}

const NEWLINE: u16 = '\n' as u16;

/// Returns true if a unit of text can start at position `pos`.
/// The start and the end of the text are boundaries for every unit.
fn is_boundary(text: &[u16], pos: usize, unit: TextUnit) -> bool {
    if pos == 0 || pos >= text.len() {
        return true;
    }
    let prev = text[pos - 1];
    let cur = text[pos];
    match unit {
        TextUnit_Character => {
            // Don't split a surrogate pair
            !((0xd800..0xdc00).contains(&prev) && (0xdc00..0xe000).contains(&cur))
        }
        // A word runs up to the start of the next word, so it includes
        // the whitespace that follows it
        TextUnit_Word => prev == NEWLINE || (is_space(prev) && !is_space(cur)),
        TextUnit_Line | TextUnit_Paragraph => prev == NEWLINE,
        // Format, Page and Document: the text is a single unit
        _ => false,
    }
}

/// The nearest boundary after `pos`, if `pos` isn't already at the end
fn next_boundary(text: &[u16], pos: usize, unit: TextUnit) -> Option<usize> {
    (pos + 1..=text.len()).find(|&p| is_boundary(text, p, unit))
}

/// The nearest boundary before `pos`, if `pos` isn't already at the start
fn prev_boundary(text: &[u16], pos: usize, unit: TextUnit) -> Option<usize> {
    (0..pos.min(text.len()))
        .rev()
        .find(|&p| is_boundary(text, p, unit))
}

/// The start of the unit that contains `pos`
fn unit_start(text: &[u16], pos: usize, unit: TextUnit) -> usize {
    let pos = pos.min(text.len());
    if is_boundary(text, pos, unit) && pos < text.len() {
        pos
    } else {
        prev_boundary(text, pos, unit).unwrap_or(0)
    }
}

/// Moves `pos` by up to `count` boundaries, backwards if negative.
/// Returns the new position and the signed number of boundaries moved.
fn move_by(text: &[u16], pos: usize, unit: TextUnit, count: i32) -> (usize, i32) {
    let mut pos = pos.min(text.len());
    let mut moved = 0;
    while moved != count {
        let next = if count > 0 {
            next_boundary(text, pos, unit)
        } else {
            prev_boundary(text, pos, unit)
        };
        match next {
            Some(next) => pos = next,
            None => break,
        }
        moved += count.signum();
    }
    (pos, moved)
}

/// A span of the text that was current when the range was created
#[implement(ITextRangeProvider)]
struct TextRange {
    hwnd: isize,
    text: Arc<Vec<u16>>,
    /// start and end, in UTF-16 code units; start <= end <= text.len()
    span: Mutex<(usize, usize)>,
}

impl TextRange {
    fn span(&self) -> (usize, usize) {
        *self.span.lock().unwrap()
    }

    fn endpoint(&self, endpoint: TextPatternRangeEndpoint) -> usize {
        let (start, end) = self.span();
        if endpoint == TextPatternRangeEndpoint_Start {
            start
        } else {
            end
        }
    }

    /// Moves one endpoint to `pos`, bringing the other along if needed
    /// to keep the range well formed.
    fn set_endpoint(&self, endpoint: TextPatternRangeEndpoint, pos: usize) {
        let mut span = self.span.lock().unwrap();
        if endpoint == TextPatternRangeEndpoint_Start {
            span.0 = pos;
            span.1 = span.1.max(pos);
        } else {
            span.1 = pos;
            span.0 = span.0.min(pos);
        }
    }

    /// Resolves a range that UI Automation passed back to us.
    /// It only ever passes ranges that we created.
    fn from_interface(range: Option<&ITextRangeProvider>) -> Result<&TextRange> {
        let range = range.ok_or_else(|| Error::from(wf::E_INVALIDARG))?;
        Ok(unsafe { range.as_impl() })
    }
}

impl ITextRangeProvider_Impl for TextRange_Impl {
    fn Clone(&self) -> Result<ITextRangeProvider> {
        Ok(TextRange {
            hwnd: self.hwnd,
            text: Arc::clone(&self.text),
            span: Mutex::new(self.span()),
        }
        .into())
    }

    fn Compare(&self, range: Option<&ITextRangeProvider>) -> Result<wf::BOOL> {
        let other = TextRange::from_interface(range)?;
        Ok((self.span() == other.span()).into())
    }

    fn CompareEndpoints(
        &self,
        endpoint: TextPatternRangeEndpoint,
        targetrange: Option<&ITextRangeProvider>,
        targetendpoint: TextPatternRangeEndpoint,
    ) -> Result<i32> {
        let other = TextRange::from_interface(targetrange)?;
        Ok(self.endpoint(endpoint) as i32 - other.endpoint(targetendpoint) as i32)
    }

    fn ExpandToEnclosingUnit(&self, unit: TextUnit) -> Result<()> {
        let mut span = self.span.lock().unwrap();
        let start = unit_start(&self.text, span.0, unit);
        let end = next_boundary(&self.text, start, unit).unwrap_or(self.text.len());
        *span = (start, end);
        Ok(())
    }

    fn FindAttribute(
        &self,
        _attributeid: UIA_TEXTATTRIBUTE_ID,
        _val: &VARIANT,
        _backward: wf::BOOL,
    ) -> Result<ITextRangeProvider> {
        Err(nothing())
    }

    fn FindText(
        &self,
        _text: &BSTR,
        _backward: wf::BOOL,
        _ignorecase: wf::BOOL,
    ) -> Result<ITextRangeProvider> {
        Err(nothing())
    }

    fn GetAttributeValue(&self, attributeid: UIA_TEXTATTRIBUTE_ID) -> Result<VARIANT> {
        if attributeid == UIA_IsReadOnlyAttributeId {
            Ok(VARIANT::from(false))
        } else {
            Ok(VARIANT::from(unsafe { UiaGetReservedNotSupportedValue()? }))
        }
    }

    fn GetBoundingRectangles(&self) -> Result<*mut SAFEARRAY> {
        unsafe { empty_array(VT_R8) }
    }

    fn GetEnclosingElement(&self) -> Result<IRawElementProviderSimple> {
        Ok(TerminalProvider { hwnd: self.hwnd }.into())
    }

    fn GetText(&self, maxlength: i32) -> Result<BSTR> {
        let (start, end) = self.span();
        let mut text = &self.text[start..end];
        // A negative maximum means no limit
        if maxlength >= 0 && text.len() > maxlength as usize {
            text = &text[..maxlength as usize];
        }
        bstr(text)
    }

    fn Move(&self, unit: TextUnit, count: i32) -> Result<i32> {
        let mut span = self.span.lock().unwrap();
        let text = &self.text;
        if span.0 == span.1 {
            // An insertion point simply moves
            let (pos, moved) = move_by(text, span.0, unit, count);
            *span = (pos, pos);
            Ok(moved)
        } else {
            // Otherwise the range moves to cover a whole unit
            let (start, moved) = move_by(text, unit_start(text, span.0, unit), unit, count);
            let end = next_boundary(text, start, unit).unwrap_or(text.len());
            *span = (start, end);
            Ok(moved)
        }
    }

    fn MoveEndpointByUnit(
        &self,
        endpoint: TextPatternRangeEndpoint,
        unit: TextUnit,
        count: i32,
    ) -> Result<i32> {
        let (pos, moved) = move_by(&self.text, self.endpoint(endpoint), unit, count);
        self.set_endpoint(endpoint, pos);
        Ok(moved)
    }

    fn MoveEndpointByRange(
        &self,
        endpoint: TextPatternRangeEndpoint,
        targetrange: Option<&ITextRangeProvider>,
        targetendpoint: TextPatternRangeEndpoint,
    ) -> Result<()> {
        let pos = TextRange::from_interface(targetrange)?.endpoint(targetendpoint);
        self.set_endpoint(endpoint, pos.min(self.text.len()));
        Ok(())
    }

    fn Select(&self) -> Result<()> {
        Err(wf::E_NOTIMPL.into())
    }

    fn AddToSelection(&self) -> Result<()> {
        Err(wf::E_NOTIMPL.into())
    }

    fn RemoveFromSelection(&self) -> Result<()> {
        Err(wf::E_NOTIMPL.into())
    }

    fn ScrollIntoView(&self, _aligntotop: wf::BOOL) -> Result<()> {
        Ok(())
    }

    fn GetChildren(&self) -> Result<*mut SAFEARRAY> {
        unsafe { empty_array(VT_UNKNOWN) }
    }
}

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
#[implement(
    IRawElementProviderSimple,
    IRawElementProviderFragment,
    IValueProvider,
    ITextProvider,
    ITextProvider2
)]
struct TerminalProvider {
    hwnd: isize,
}

impl IRawElementProviderSimple_Impl for TerminalProvider_Impl {
    fn ProviderOptions(&self) -> Result<ProviderOptions> {
        Ok(ProviderOptions_ServerSideProvider)
    }

    fn GetPatternProvider(&self, patternid: UIA_PATTERN_ID) -> Result<IUnknown> {
        let provider = TerminalProvider { hwnd: self.hwnd };
        match patternid {
            UIA_ValuePatternId => IValueProvider::from(provider).cast(),
            UIA_TextPatternId => ITextProvider::from(provider).cast(),
            UIA_TextPattern2Id => ITextProvider2::from(provider).cast(),
            _ => Err(nothing()),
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
        bstr(&Snapshot::of_window(self.hwnd).text)
    }

    fn IsReadOnly(&self) -> Result<wf::BOOL> {
        Ok(wf::FALSE)
    }
}

impl ITextProvider_Impl for TerminalProvider_Impl {
    fn GetSelection(&self) -> Result<*mut SAFEARRAY> {
        // The selection is reported as the insertion point at the cursor
        let caret = Snapshot::of_window(self.hwnd).caret_range(self.hwnd);
        unsafe { array_of_range(caret) }
    }

    fn GetVisibleRanges(&self) -> Result<*mut SAFEARRAY> {
        let document = Snapshot::of_window(self.hwnd).document_range(self.hwnd);
        unsafe { array_of_range(document) }
    }

    fn RangeFromChild(
        &self,
        _childelement: Option<&IRawElementProviderSimple>,
    ) -> Result<ITextRangeProvider> {
        // There are no child elements
        Err(wf::E_INVALIDARG.into())
    }

    fn RangeFromPoint(&self, _point: &UiaPoint) -> Result<ITextRangeProvider> {
        // Positions within the text aren't mapped to the screen
        Ok(Snapshot::of_window(self.hwnd).caret_range(self.hwnd))
    }

    fn DocumentRange(&self) -> Result<ITextRangeProvider> {
        Ok(Snapshot::of_window(self.hwnd).document_range(self.hwnd))
    }

    fn SupportedTextSelection(&self) -> Result<SupportedTextSelection> {
        Ok(SupportedTextSelection_Single)
    }
}

impl ITextProvider2_Impl for TerminalProvider_Impl {
    fn RangeFromAnnotation(
        &self,
        _annotationelement: Option<&IRawElementProviderSimple>,
    ) -> Result<ITextRangeProvider> {
        // There are no annotations
        Err(wf::E_INVALIDARG.into())
    }

    fn GetCaretRange(&self, isactive: *mut wf::BOOL) -> Result<ITextRangeProvider> {
        if !isactive.is_null() {
            unsafe { *isactive = has_keyboard_focus(self.hwnd).into() };
        }
        Ok(Snapshot::of_window(self.hwnd).caret_range(self.hwnd))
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
    TEXT_SOURCES.lock().unwrap().remove(&(hwnd as isize));
    UiaReturnRawElementProvider(
        to_hwnd(hwnd as isize),
        wf::WPARAM(0),
        wf::LPARAM(0),
        None::<&IRawElementProviderSimple>,
    );
}

#[cfg(test)]
mod test {
    use super::*;

    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn snapshot_cursor_is_in_utf16_units() {
        // "\u{3042}" is 3 bytes and 1 unit; the emoji is 4 bytes and 2 units
        let snapshot = Snapshot::new(AccessibleText {
            text: "a\u{3042}\u{1f600}b".to_string(),
            cursor: 8,
        });
        assert_eq!(snapshot.cursor, 4);
        assert_eq!(snapshot.text.len(), 5);
    }

    #[test]
    fn snapshot_cursor_is_clamped() {
        let past_end = Snapshot::new(AccessibleText {
            text: "abc".to_string(),
            cursor: 99,
        });
        assert_eq!(past_end.cursor, 3);

        // A cursor inside a multi-byte character falls back to its start
        let inside = Snapshot::new(AccessibleText {
            text: "\u{3042}b".to_string(),
            cursor: 1,
        });
        assert_eq!(inside.cursor, 0);
    }

    #[test]
    fn character_boundaries_keep_surrogate_pairs_whole() {
        let text = utf16("a\u{1f600}b");
        assert_eq!(next_boundary(&text, 0, TextUnit_Character), Some(1));
        assert_eq!(next_boundary(&text, 1, TextUnit_Character), Some(3));
        assert_eq!(prev_boundary(&text, 3, TextUnit_Character), Some(1));
        assert_eq!(next_boundary(&text, 4, TextUnit_Character), None);
        assert_eq!(prev_boundary(&text, 0, TextUnit_Character), None);
    }

    #[test]
    fn word_and_line_boundaries() {
        let text = utf16("ls  -l\nfoo bar");
        // "ls  " "-l\n" "foo " "bar"
        assert_eq!(next_boundary(&text, 0, TextUnit_Word), Some(4));
        assert_eq!(next_boundary(&text, 4, TextUnit_Word), Some(7));
        assert_eq!(next_boundary(&text, 7, TextUnit_Word), Some(11));
        assert_eq!(next_boundary(&text, 11, TextUnit_Word), Some(14));
        assert_eq!(unit_start(&text, 5, TextUnit_Word), 4);

        assert_eq!(next_boundary(&text, 0, TextUnit_Line), Some(7));
        assert_eq!(unit_start(&text, 9, TextUnit_Line), 7);
        assert_eq!(unit_start(&text, 3, TextUnit_Line), 0);
        // The end of the text belongs to the last line
        assert_eq!(unit_start(&text, 14, TextUnit_Line), 7);

        assert_eq!(next_boundary(&text, 3, TextUnit_Document), Some(14));
        assert_eq!(unit_start(&text, 9, TextUnit_Document), 0);
    }

    #[test]
    fn move_by_stops_at_the_ends() {
        let text = utf16("one\ntwo\nthree");
        assert_eq!(move_by(&text, 0, TextUnit_Line, 1), (4, 1));
        assert_eq!(move_by(&text, 0, TextUnit_Line, 5), (13, 3));
        assert_eq!(move_by(&text, 13, TextUnit_Line, -1), (8, -1));
        assert_eq!(move_by(&text, 9, TextUnit_Line, -5), (0, -3));
        assert_eq!(move_by(&text, 5, TextUnit_Character, 0), (5, 0));
    }

    #[test]
    fn empty_text() {
        let text: Vec<u16> = vec![];
        assert_eq!(next_boundary(&text, 0, TextUnit_Line), None);
        assert_eq!(prev_boundary(&text, 0, TextUnit_Line), None);
        assert_eq!(unit_start(&text, 0, TextUnit_Line), 0);
        assert_eq!(move_by(&text, 0, TextUnit_Word, 3), (0, 0));
    }
}
