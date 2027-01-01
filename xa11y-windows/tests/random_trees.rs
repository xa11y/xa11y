//! Random selectors against random trees, through the real UI Automation.
//!
//! The test starts itself again as an application whose window has a random
//! tree for content, served through UIA's provider interfaces with no controls
//! behind it. Everything between that and the answers is the real thing. The
//! tree is known, so this checks how the provider reads it as well as how it
//! resolves selectors.
//!
//! The provider takes different paths for different toolkits, so the window
//! claims to be from each of them in turn.
//!
//! `XA11Y_RANDOM_SEED` and `XA11Y_RANDOM_TREES` run other and more cases.

#![cfg(target_os = "windows")]

use std::sync::{Arc, OnceLock};

use windows::core::{implement, w, Error, IUnknown, Result, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED, SAFEARRAY};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{SafeArrayCreateVector, SafeArrayPutElement};
use windows::Win32::System::Variant::{VARIANT, VT_I4};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use xa11y_core::random_app::{check_provider, App, WINDOW};
use xa11y_core::{ElementData, Role};
use xa11y_windows::WindowsProvider;

/// The toolkits the provider treats differently, and one it has never heard of.
const TOOLKITS: [&str; 4] = ["Qt", "WPF", "Chrome", "Random"];

// ── The application ─────────────────────────────────────────────────

/// Set before the window is made.
static THE_APP: OnceLock<Arc<App>> = OnceLock::new();

#[implement(
    IRawElementProviderSimple,
    IRawElementProviderFragment,
    IRawElementProviderFragmentRoot
)]
struct Node {
    hwnd: usize,
    app: Arc<App>,
    index: usize,
}

impl Node {
    fn other(&self, index: usize) -> Self {
        Self {
            hwnd: self.hwnd,
            app: Arc::clone(&self.app),
            index,
        }
    }
}

impl IRawElementProviderSimple_Impl for Node_Impl {
    fn ProviderOptions(&self) -> Result<ProviderOptions> {
        Ok(ProviderOptions_ServerSideProvider)
    }
    fn GetPatternProvider(&self, _pattern: UIA_PATTERN_ID) -> Result<IUnknown> {
        Err(Error::empty())
    }
    #[allow(non_upper_case_globals, reason = "the SDK's own names")]
    fn GetPropertyValue(&self, property: UIA_PROPERTY_ID) -> Result<VARIANT> {
        let data = &self.app.tree.nodes[self.index];
        Ok(match property {
            UIA_NamePropertyId => data.name.as_deref().unwrap_or("").into(),
            UIA_AutomationIdPropertyId => self.index.to_string().as_str().into(),
            UIA_FrameworkIdPropertyId => TOOLKITS[(self.app.seed % 4) as usize].into(),
            UIA_IsEnabledPropertyId => true.into(),
            // Toolkits leave layout nodes out of these views. We report all.
            UIA_IsControlElementPropertyId | UIA_IsContentElementPropertyId => {
                (self.index == WINDOW || !self.index.is_multiple_of(3)).into()
            }
            UIA_ControlTypePropertyId => match data.role {
                Role::Window => UIA_WindowControlTypeId,
                Role::Group => UIA_GroupControlTypeId,
                Role::List => UIA_ListControlTypeId,
                Role::Button => UIA_ButtonControlTypeId,
                Role::StaticText => UIA_TextControlTypeId,
                other => panic!("random trees have no {other:?}"),
            }
            .0
            .into(),
            _ => VARIANT::default(),
        })
    }
    fn HostRawElementProvider(&self) -> Result<IRawElementProviderSimple> {
        match self.index {
            WINDOW => unsafe { UiaHostProviderFromHwnd(HWND(self.hwnd as _)) },
            _ => Err(Error::empty()),
        }
    }
}

impl IRawElementProviderFragment_Impl for Node_Impl {
    #[allow(non_upper_case_globals, reason = "the SDK's own names")]
    fn Navigate(&self, direction: NavigateDirection) -> Result<IRawElementProviderFragment> {
        let below = &self.app.tree.children;
        let parent = self.app.parents[self.index];
        let sibling = |step: isize| {
            let level = &below[parent];
            let at = level.iter().position(|node| *node == self.index)?;
            level.get(at.checked_add_signed(step)?)
        };
        let to = match direction {
            NavigateDirection_FirstChild => {
                self.app.count_listing(self.index);
                below[self.index].first()
            }
            NavigateDirection_LastChild => below[self.index].last(),
            NavigateDirection_NextSibling => sibling(1),
            NavigateDirection_PreviousSibling => sibling(-1),
            NavigateDirection_Parent => Some(&parent).filter(|parent| **parent != 0),
            _ => None,
        };
        let to = to.ok_or_else(Error::empty)?;
        Ok(self.other(*to).into())
    }
    fn GetRuntimeId(&self) -> Result<*mut SAFEARRAY> {
        if self.index == WINDOW {
            // UIA makes a window's own from its handle.
            return Err(Error::empty());
        }
        let id = [UiaAppendRuntimeId as i32, self.index as i32];
        // SAFETY: a new array of two VT_I4, filled in bounds from an i32 each.
        unsafe {
            let array = SafeArrayCreateVector(VT_I4, 0, 2);
            for (at, part) in id.iter().enumerate() {
                SafeArrayPutElement(array, &(at as i32), (&raw const *part).cast())?;
            }
            Ok(array)
        }
    }
    fn BoundingRectangle(&self) -> Result<UiaRect> {
        Ok(UiaRect {
            left: 10.0,
            top: 10.0,
            width: 100.0,
            height: 100.0,
        })
    }
    fn GetEmbeddedFragmentRoots(&self) -> Result<*mut SAFEARRAY> {
        Err(Error::empty())
    }
    fn SetFocus(&self) -> Result<()> {
        Ok(())
    }
    fn FragmentRoot(&self) -> Result<IRawElementProviderFragmentRoot> {
        Ok(self.other(WINDOW).into())
    }
}

impl IRawElementProviderFragmentRoot_Impl for Node_Impl {
    fn ElementProviderFromPoint(&self, _x: f64, _y: f64) -> Result<IRawElementProviderFragment> {
        Err(Error::empty())
    }
    fn GetFocus(&self) -> Result<IRawElementProviderFragment> {
        Err(Error::empty())
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let app = THE_APP.get().expect("set before the window is made");
    match message {
        // Only the low half is defined for this message.
        WM_GETOBJECT if lparam.0 as i32 == UiaRootObjectId => {
            let root: IRawElementProviderSimple = Node {
                hwnd: hwnd.0 as usize,
                app: Arc::clone(app),
                index: WINDOW,
            }
            .into();
            unsafe { UiaReturnRawElementProvider(hwnd, wparam, lparam, &root) }
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

/// Be the application, until the test ends.
fn run_app(app: Arc<App>) -> ! {
    assert!(THE_APP.set(Arc::clone(&app)).is_ok(), "one app per process");
    // SAFETY: an ordinary window and message loop, all on this thread.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED)
            .ok()
            .expect("COM starts");
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: GetModuleHandleW(PCWSTR::null())
                .expect("this module")
                .into(),
            lpszClassName: w!("xa11y-random-tree"),
            ..Default::default()
        };
        assert_ne!(RegisterClassW(&class), 0, "window class");
        // A popup has no title bar, which would be more nodes.
        let hwnd = CreateWindowExW(
            WS_EX_NOACTIVATE,
            class.lpszClassName,
            w!("window"),
            WS_POPUP,
            0,
            0,
            200,
            200,
            None,
            None,
            Some(class.hInstance),
            None,
        )
        .expect("a window");
        // The result is whether it was visible before.
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        app.ready();
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            DispatchMessageW(&message);
        }
    }
    std::process::exit(0)
}

// ── The test ────────────────────────────────────────────────────────

/// The node `element` is. A window's `stable_id` is its handle, so this reads
/// the automation ID itself.
fn identify(element: &ElementData) -> Option<usize> {
    element.raw.get("automation_id")?.as_str()?.parse().ok()
}

#[test]
fn random_selectors_match_the_contract_on_random_trees() {
    if let Some(app) = App::from_env() {
        run_app(app);
    }
    let provider = WindowsProvider::new().expect("UI Automation");
    check_provider(&provider, 12, identify);
}
