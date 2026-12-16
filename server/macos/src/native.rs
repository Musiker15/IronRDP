//! Public macOS APIs for sharing the main display or individual applications.
//!
//! Every function here acts on the logged-in user's desktop.
//! Capture needs Screen Recording permission, and input and window control need Accessibility permission;
//! a missing permission is reported as an error, never bypassed.

use core::ffi::c_void;
use core::ptr::NonNull;
use core::time::Duration;
use std::process::Command;
use std::sync::{Arc, Weak};
use std::time::Instant;

use anyhow::{Context as _, anyhow, bail, ensure};
use block2::RcBlock;
use ironrdp_pdu::window::IconInfo;
use objc2::rc::Retained;
use objc2::{AnyThread as _, MainThreadMarker};
use objc2_app_kit::{NSApplicationActivationOptions, NSCursor, NSRunningApplication, NSScreen};
use objc2_application_services::{AXError, AXIsProcessTrusted, AXUIElement, AXValue, AXValueType};
use objc2_core_foundation::{CFArray, CFBoolean, CFRetained, CFString, CFType, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGDataProvider, CGDisplayBounds, CGEvent, CGEventField,
    CGEventFlags, CGEventTapLocation, CGEventType, CGImage, CGImageAlphaInfo, CGImageByteOrderInfo, CGMainDisplayID,
    CGMouseButton, CGPreflightPostEventAccess, CGPreflightScreenCaptureAccess, CGScrollEventUnit,
    CGSessionCopyCurrentDictionary, CGWindowListCopyWindowInfo, CGWindowListCreate, CGWindowListOption,
    kCGNullWindowID, kCGWindowBounds, kCGWindowIsOnscreen, kCGWindowLayer, kCGWindowName, kCGWindowNumber,
    kCGWindowOwnerPID,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString, ns_string};
use objc2_screen_capture_kit::{
    SCContentFilter, SCScreenshotManager, SCShareableContent, SCStreamConfiguration, SCWindow,
};
use tokio::sync::mpsc;

#[path = "native_stream.rs"]
mod stream;
pub(crate) use stream::WindowStream;

const WINDOW_ACTION_MATCH_TIMEOUT: Duration = Duration::from_secs(2);
const WINDOW_ACTION_MATCH_INTERVAL: Duration = Duration::from_millis(100);
pub(crate) const CAPTURE_TIMEOUT: Duration = Duration::from_secs(5);

/// Reads a CoreGraphics window-list key constant.
macro_rules! window_key {
    ($key:ident) => {
        // SAFETY: CoreGraphics window-list keys are immutable CFString statics.
        unsafe { $key }
    };
}

/// Privacy permissions the server depends on, as macOS reports them for this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Permissions {
    pub(crate) screen_capture: bool,
    pub(crate) accessibility: bool,
    pub(crate) post_events: bool,
}

impl Permissions {
    pub(crate) fn query() -> Self {
        Self {
            screen_capture: CGPreflightScreenCaptureAccess(),
            // SAFETY: takes no arguments and only reads this process's trust state.
            accessibility: unsafe { AXIsProcessTrusted() },
            post_events: CGPreflightPostEventAccess(),
        }
    }

    pub(crate) fn control_allowed(self) -> bool {
        self.accessibility && self.post_events
    }
}

/// Checks the server's own Quartz session, not just the user currently listed on `/dev/console`.
pub(crate) fn console_active() -> bool {
    // UNTESTED: A real user switch must clear the old session's on-console flag to stop desktop access.
    // Check it with fast user switching before qualifying a new macOS version.
    let Some(session) = CGSessionCopyCurrentDictionary() else {
        return false;
    };
    // SAFETY: The Quartz session dictionary is toll-free bridged to NSDictionary with string keys.
    let session = unsafe { &*core::ptr::from_ref(&*session).cast() };
    // SAFETY: geteuid takes no arguments and has no preconditions.
    owns_console(session, unsafe { libc::geteuid() })
}

fn owns_console(session: &NSDictionary<NSString, objc2::runtime::AnyObject>, uid: u32) -> bool {
    // CGSession.h defines these keys as CFSTR macros, not exported symbols.
    uid != 0
        && number(session, ns_string!("kCGSSessionUserIDKey")) == Some(i64::from(uid))
        && number(session, ns_string!("kCGSSessionOnConsoleKey")) == Some(1)
        && number(session, ns_string!("kCGSessionLoginDoneKey")) == Some(1)
}

/// A rectangle in global display points, origin at the top left of the main display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Bounds {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl Bounds {
    pub(crate) fn fit_inside(self, area: Self) -> Self {
        let width = self.width.min(area.width);
        let height = self.height.min(area.height);
        Self {
            x: self.x.clamp(area.x, area.x.saturating_add_unsigned(area.width - width)),
            y: self
                .y
                .clamp(area.y, area.y.saturating_add_unsigned(area.height - height)),
            width,
            height,
        }
    }
}

/// A window belonging to a published application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NativeWindow {
    pub(crate) id: u32,
    pub(crate) pid: i32,
    pub(crate) owner: Option<u32>,
    /// Window server level: 0 for document windows, higher for menus, popups, and panels.
    pub(crate) layer: i64,
    pub(crate) bounds: Bounds,
    /// Off screen: minimized, hidden, or on another Space.
    pub(crate) minimized: bool,
    /// Available only with Screen Recording permission.
    pub(crate) title: Option<String>,
}

impl NativeWindow {
    pub(crate) fn is_popup(&self) -> bool {
        self.layer != 0 || self.owner.is_some()
    }
}

/// Main display size in logical points.
pub(crate) fn main_display_size() -> (u16, u16) {
    let bounds = CGDisplayBounds(CGMainDisplayID());
    (clamp_u16(bounds.size.width), clamp_u16(bounds.size.height))
}

pub(crate) fn work_area() -> anyhow::Result<Bounds> {
    let mtm = MainThreadMarker::new().context("screen geometry requires the main thread")?;
    let screen = NSScreen::screens(mtm)
        .firstObject()
        .context("main display unavailable")?;
    let frame = screen.visibleFrame();
    ensure!(
        1.0 <= frame.size.width && 1.0 <= frame.size.height,
        "empty main display work area"
    );
    // AppKit measures from the bottom left, Accessibility from the top left.
    Ok(Bounds {
        x: round_i32(frame.origin.x),
        y: round_i32(screen.frame().size.height - frame.origin.y - frame.size.height),
        width: round_u32(frame.size.width),
        height: round_u32(frame.size.height),
    })
}

/// Lists the windows owned by `pids`, on-screen windows topmost first.
pub(crate) fn list_windows(pids: &[i32]) -> anyhow::Result<Vec<NativeWindow>> {
    if pids.is_empty() {
        return Ok(Vec::new());
    }
    // Off-screen windows are listed too, so that a minimized window is not mistaken for a closed one.
    let options = CGWindowListOption::OptionAll | CGWindowListOption::ExcludeDesktopElements;
    let list = CGWindowListCopyWindowInfo(options, kCGNullWindowID).context("window list unavailable")?;
    // SAFETY: CFArray and NSArray are toll-free bridged, and the window list holds dictionaries.
    let list: &NSArray<NSDictionary<NSString, objc2::runtime::AnyObject>> =
        unsafe { &*(core::ptr::from_ref::<CFArray>(&list).cast()) };

    let mut windows = Vec::new();
    for entry in list.iter() {
        let Some(pid) = number(&entry, cf_key(window_key!(kCGWindowOwnerPID))).and_then(|n| i32::try_from(n).ok())
        else {
            continue;
        };
        if !pids.contains(&pid) {
            continue;
        }
        let Some(id) = number(&entry, cf_key(window_key!(kCGWindowNumber))).and_then(|n| u32::try_from(n).ok()) else {
            continue;
        };
        let layer = number(&entry, cf_key(window_key!(kCGWindowLayer))).unwrap_or(0);
        let Some(bounds) = bounds(&entry) else {
            continue;
        };
        if bounds.width == 0 || bounds.height == 0 {
            continue;
        }
        let on_screen = number(&entry, cf_key(window_key!(kCGWindowIsOnscreen))).is_some_and(|value| value != 0);
        let title = entry
            .objectForKey(cf_key(window_key!(kCGWindowName)))
            .and_then(|value| value.downcast::<NSString>().ok())
            .map(|value| value.to_string())
            .filter(|value| !value.is_empty());
        windows.push(NativeWindow {
            id,
            pid,
            owner: None,
            layer,
            bounds,
            minimized: !on_screen,
            title,
        });
    }
    // Only the on-screen query guarantees front-to-back order, including after a restore.
    if 1 < windows.len() {
        let options = CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
        let order = CGWindowListCreate(options, kCGNullWindowID).context("window stacking order unavailable")?;
        let indices = 0..order.count();
        windows.sort_by_cached_key(|window| {
            indices
                .clone()
                .find(|&index| {
                    // SAFETY: The index is in bounds and CGWindowListCreate stores integer IDs, not CF objects.
                    let id = unsafe { order.value_at_index(index) }.addr();
                    u32::try_from(id) == Ok(window.id)
                })
                .unwrap_or(isize::MAX)
        });
    }
    Ok(windows)
}

struct AxWindow {
    bounds: Bounds,
    title: Option<String>,
    minimized: Option<bool>,
}

impl AxWindow {
    fn read(element: &AXUIElement) -> anyhow::Result<Self> {
        Ok(Self {
            bounds: ax_bounds(element)?,
            title: ax_string(element, "AXTitle"),
            minimized: ax_attribute(element, "AXMinimized")
                .ok()
                .and_then(|value| value.downcast_ref::<CFBoolean>().map(CFBoolean::as_bool)),
        })
    }

    fn matches(&self, window: &NativeWindow, snapshot: &[NativeWindow]) -> bool {
        let same_window = |other: &NativeWindow| {
            window.pid == other.pid
                && self.bounds == other.bounds
                && !matches!((&self.title, &other.title), (Some(ax), Some(cg)) if ax != cg)
        };
        if !same_window(window) {
            return false;
        }
        if self.minimized == Some(true) {
            return window.minimized;
        }
        // CoreGraphics also marks hidden windows and windows on another Space as off screen.
        // A visible match already accounts for this AX window, not a closed twin left in the snapshot.
        !window.minimized || !snapshot.iter().any(|other| !other.minimized && same_window(other))
    }
}

/// Reconciles off-screen window server entries and focused sheets with Accessibility.
pub(crate) fn reconcile_windows(pid: i32, windows: &mut Vec<NativeWindow>) -> anyhow::Result<()> {
    if !windows.iter().any(|window| window.pid == pid) || (windows.len() == 1 && !windows[0].minimized) {
        return Ok(());
    }
    // SAFETY: Creating an application element has no preconditions.
    let app = unsafe { AXUIElement::new_application(pid) };
    ax_check(
        // SAFETY: The timeout is a positive number of seconds on a valid application element.
        unsafe { app.set_messaging_timeout(0.1) },
        "AXUIElementSetMessagingTimeout",
    )?;

    if windows.iter().any(|window| window.pid == pid && window.minimized) {
        let elements = ax_attribute(&app, "AXWindows")?;
        // SAFETY: AXWindows is a CFArray of AXUIElement.
        let elements: &CFArray<AXUIElement> = unsafe { &*(core::ptr::from_ref::<CFType>(&elements).cast()) };
        let ax_windows = elements
            .iter()
            .map(|element| AxWindow::read(&element))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let closed: Vec<_> = windows
            .iter()
            .filter(|window| window.pid == pid && window.minimized)
            .filter(|window| !ax_windows.iter().any(|ax| ax.matches(window, windows)))
            .map(|window| window.id)
            .collect();
        windows.retain(|window| !closed.contains(&window.id));
    }

    // Panels and menus belong with the application's main document, not the first window in the list.
    if windows.iter().any(|window| window.pid == pid && window.layer != 0)
        && let Ok(main) = ax_attribute(&app, "AXMainWindow")
        && let Some(main) = main.downcast_ref::<AXUIElement>()
        && let Some(index) = unique_window(windows, pid, ax_bounds(main)?, || ax_string(main, "AXTitle"))
        && windows[index].layer == 0
    {
        let id = windows[index].id;
        for window in windows
            .iter_mut()
            .filter(|window| window.pid == pid && window.layer != 0)
        {
            window.owner = Some(id);
        }
    }
    let Ok(mut element) = ax_attribute(&app, "AXFocusedWindow") else {
        return Ok(());
    };
    let focused = element
        .downcast_ref::<AXUIElement>()
        .context("invalid AXFocusedWindow")?;
    let Some(index) = unique_window(windows, pid, ax_bounds(focused)?, || ax_string(focused, "AXTitle")) else {
        return Ok(());
    };
    let mut child = index;
    for _ in 0..windows.len() {
        let sheet = element.downcast_ref::<AXUIElement>().context("invalid sheet element")?;
        if ax_string(sheet, "AXRole").as_deref() != Some("AXSheet") {
            break;
        }
        element = ax_attribute(sheet, "AXParent")?;
        let parent = element.downcast_ref::<AXUIElement>().context("invalid sheet parent")?;
        let Some(owner) = unique_window(windows, pid, ax_bounds(parent)?, || ax_string(parent, "AXTitle"))
            .filter(|owner| *owner != child)
        else {
            break;
        };
        windows[child].owner = Some(windows[owner].id);
        child = owner;
    }
    // CoreGraphics can list a document before its key modal panel.
    if is_active(pid) {
        windows[..=index].rotate_right(1);
    }
    Ok(())
}

fn unique_window(
    windows: &[NativeWindow],
    pid: i32,
    bounds: Bounds,
    title: impl FnOnce() -> Option<String>,
) -> Option<usize> {
    let candidates = windows
        .iter()
        .enumerate()
        .filter(|(_, window)| window.pid == pid && !window.minimized && window.bounds == bounds);
    let mut matches = candidates.clone();
    let (index, _) = matches.next()?;
    if matches.next().is_none() {
        return Some(index);
    }
    // Read AXTitle only for coincident windows, and never rule out a candidate with an unknown title.
    let title = title()?;
    let mut by_title = None;
    for (index, window) in candidates {
        if window.title.as_ref()? == &title {
            if by_title.is_some() {
                return None;
            }
            by_title = Some(index);
        }
    }
    by_title
}

fn cf_key(key: &CFString) -> &NSString {
    // SAFETY: CFString and NSString are toll-free bridged.
    unsafe { &*(core::ptr::from_ref(key).cast()) }
}

fn number(entry: &NSDictionary<NSString, objc2::runtime::AnyObject>, key: &NSString) -> Option<i64> {
    let value = entry.objectForKey(key)?;
    let value = value.downcast::<NSNumber>().ok()?;
    Some(value.longLongValue())
}

fn bounds(entry: &NSDictionary<NSString, objc2::runtime::AnyObject>) -> Option<Bounds> {
    let value = entry.objectForKey(cf_key(window_key!(kCGWindowBounds)))?;
    let dict = value.downcast::<NSDictionary>().ok()?;
    // SAFETY: the bounds dictionary maps NSString keys to NSNumber values.
    let dict: &NSDictionary<NSString, objc2::runtime::AnyObject> = unsafe { &*(Retained::as_ptr(&dict).cast()) };
    let field = |name: &str| -> Option<f64> {
        let value = dict.objectForKey(&NSString::from_str(name))?;
        Some(value.downcast::<NSNumber>().ok()?.doubleValue())
    };
    Some(Bounds {
        x: round_i32(field("X")?),
        y: round_i32(field("Y")?),
        width: round_u32(field("Width")?),
        height: round_u32(field("Height")?),
    })
}

#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "display sizes are small positive point values"
)]
fn clamp_u16(value: f64) -> u16 {
    value.round().clamp(1.0, f64::from(u16::MAX)) as u16
}

#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    reason = "float-to-int `as` saturates, and window coordinates in points are far inside i32"
)]
fn round_i32(value: f64) -> i32 {
    value.round() as i32
}

#[expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "float-to-int `as` saturates, and negative sizes are clamped to zero first"
)]
fn round_u32(value: f64) -> u32 {
    value.round().max(0.0) as u32
}

/// Launches or reopens the application with `bundle_id` and returns its process ID.
///
/// macOS applications are single-instance, so reopening a running application activates it rather than starting
/// another copy, and a reconnecting client does not duplicate the application.
pub(crate) async fn launch(bundle_id: &str) -> anyhow::Result<i32> {
    let status = tokio::task::spawn_blocking({
        let bundle_id = bundle_id.to_owned();
        move || {
            ensure!(
                objc2::rc::autoreleasepool(|_| console_active()),
                "console session is no longer active"
            );
            Command::new("/usr/bin/open")
                .arg("-b")
                .arg(bundle_id)
                .status()
                .context("failed to run /usr/bin/open")
        }
    })
    .await
    .context("launch task failed")??;
    ensure!(status.success(), "open -b {bundle_id} failed with {status}");

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(pid) = running_pid(bundle_id) {
            return Ok(pid);
        }
        if Instant::now() >= deadline {
            bail!("{bundle_id} did not start within 15 seconds");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Returns the process ID of the running application with `bundle_id`, if any.
pub(crate) fn running_pid(bundle_id: &str) -> Option<i32> {
    let apps = NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(bundle_id));
    apps.iter()
        .find(|app| !app.isTerminated())
        .map(|app| app.processIdentifier())
}

/// Returns `None` if AppKit cannot identify the process.
pub(crate) fn is_running(pid: i32, bundle_id: &str) -> Option<bool> {
    let app = running_application(pid)?;
    if app.isTerminated() {
        return Some(false);
    }
    Some(app.bundleIdentifier()?.to_string().eq_ignore_ascii_case(bundle_id))
}

fn running_application(pid: i32) -> Option<Retained<NSRunningApplication>> {
    NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
}

pub(crate) fn application_icons(pid: i32) -> Option<[IconInfo; 2]> {
    let icon = running_application(pid)?.icon()?;
    // SAFETY: AppKit accepts a null destination rectangle and no context or hints.
    let image = unsafe { icon.CGImageForProposedRect_context_hints(core::ptr::null_mut(), None, None) }?;
    Some([render_icon(&image, 16)?, render_icon(&image, 32)?])
}

fn bottom_up_bgra(image: &CGImage, width: u16, height: u16) -> Option<Vec<u8>> {
    let mut pixels = vec![0u8; usize::from(width) * usize::from(height) * 4];
    let space = CGColorSpace::new_device_rgb()?;
    // SAFETY: The context has exclusive use of the BGRA buffer until it is dropped below.
    let context = unsafe {
        CGBitmapContextCreate(
            pixels.as_mut_ptr().cast(),
            usize::from(width),
            usize::from(height),
            8,
            usize::from(width) * 4,
            Some(&space),
            CGImageByteOrderInfo::Order32Little.0 | CGImageAlphaInfo::PremultipliedFirst.0,
        )
    }?;
    CGContext::translate_ctm(Some(&context), 0.0, f64::from(height));
    CGContext::scale_ctm(Some(&context), 1.0, -1.0);
    let rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(f64::from(width), f64::from(height)));
    CGContext::draw_image(Some(&context), rect, Some(image));
    drop(context);
    Some(pixels)
}

pub(crate) fn pointer_shape(pid: i32, x: u16, y: u16) -> Option<ironrdp_server::RGBAPointer> {
    let event = CGEvent::new(None)?;
    let location = CGEvent::location(Some(&event));
    if (round_i32(location.x), round_i32(location.y)) != (i32::from(x), i32::from(y))
        || check_pointer_target(pid, x, y).is_err()
    {
        return None;
    }

    // UNTESTED: Check arrow and I-beam transitions in another app after macOS upgrades.
    // AppKit may return nil in the future, and currentCursor only describes this process.
    #[expect(
        deprecated,
        reason = "ScreenCaptureKit cannot supply a separate system cursor image and hotspot"
    )]
    let cursor = NSCursor::currentSystemCursor()?;
    let image = cursor.image();
    // SAFETY: AppKit accepts a null destination rectangle and no context or hints.
    let bitmap = unsafe { image.CGImageForProposedRect_context_hints(core::ptr::null_mut(), None, None) }?;
    render_cursor(&bitmap, image.size(), cursor.hotSpot())
}

fn render_cursor(image: &CGImage, size: CGSize, hotspot: CGPoint) -> Option<ironrdp_server::RGBAPointer> {
    if !(0.0 < size.width && 0.0 < size.height && size.width.is_finite() && size.height.is_finite()) {
        return None;
    }
    // DisplayContext exposes cache capacity but not the negotiated large-pointer flags.
    let scale = (32.0 / size.width.max(size.height)).min(1.0);
    let width = clamp_u16(size.width * scale);
    let height = clamp_u16(size.height * scale);
    Some(ironrdp_server::RGBAPointer {
        cache_index: 0,
        width,
        height,
        hot_x: u16::try_from(round_i32(hotspot.x * scale)).ok()?.min(width - 1),
        hot_y: u16::try_from(round_i32(hotspot.y * scale)).ok()?.min(height - 1),
        data: bottom_up_bgra(image, width, height)?,
    })
}

fn render_icon(image: &CGImage, dimension: u16) -> Option<IconInfo> {
    let side = usize::from(dimension);
    let pixels = bottom_up_bgra(image, dimension, dimension)?;

    // mstsc expects each 1-bpp mask row to start on a DWORD boundary.
    let mask_stride = side.div_ceil(32) * 4;
    let mut mask = vec![0; mask_stride * side];
    for (row, mask_row) in pixels.chunks_exact(side * 4).zip(mask.chunks_exact_mut(mask_stride)) {
        for (x, pixel) in row.chunks_exact(4).enumerate() {
            if pixel[3] == 0 {
                mask_row[x / 8] |= 0x80 >> (x % 8);
            }
        }
    }
    Some(IconInfo {
        cache_entry: IconInfo::NO_CACHE_ENTRY,
        cache_id: IconInfo::NO_CACHE_ID,
        bpp: 32,
        width: dimension,
        height: dimension,
        bits_mask: mask,
        color_table: Vec::new(),
        bits_color: pixels,
    })
}

/// Brings `pid` to the front so that injected input reaches it.
pub(crate) fn activate(pid: i32) -> anyhow::Result<()> {
    let app = running_application(pid).ok_or_else(|| anyhow!("process {pid} is not a running application"))?;
    let activated = app.activateWithOptions(NSApplicationActivationOptions::ActivateAllWindows);
    ensure!(activated, "macOS refused to activate process {pid}");
    Ok(())
}

pub(crate) fn is_active(pid: i32) -> bool {
    running_application(pid).is_some_and(|app| app.isActive())
}

/// Checks the actual desktop, including windows excluded from the RemoteApp capture.
pub(crate) fn check_pointer_target(pid: i32, x: u16, y: u16) -> anyhow::Result<()> {
    // SAFETY: Creating the system-wide element has no preconditions.
    let system = unsafe { AXUIElement::new_system_wide() };
    let mut hit = core::ptr::null();
    // SAFETY: `hit` is a valid out pointer for a retained element.
    let result = unsafe { system.copy_element_at_position(f32::from(x), f32::from(y), NonNull::from(&mut hit)) };
    ax_check(result, "AXUIElementCopyElementAtPosition")?;
    let hit = NonNull::new(hit.cast_mut()).context("no element at pointer")?;
    // SAFETY: The copy rule transfers ownership of the non-null element.
    let hit = unsafe { CFRetained::from_raw(hit) };
    let mut target = 0;
    // SAFETY: `target` is a valid process ID out pointer.
    ax_check(unsafe { hit.pid(NonNull::from(&mut target)) }, "AXUIElementGetPid")?;
    ensure!(target == pid, "pointer is over process {target}, not {pid}");
    Ok(())
}

/// A window control request applied through Accessibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowAction {
    Raise,
    Move(Bounds),
    Minimize,
    Restore,
    Close,
    Maximize,
}

/// Applies `action` to the Accessibility window of `window`.
/// Returns the bounds immediately before the action so Restore can undo Maximize.
///
/// The Accessibility window is identified by its owner, bounds, and title, because public APIs expose no mapping
/// from a window server number to an Accessibility element; an ambiguous match is an error rather than a guess.
pub(crate) async fn window_action(window: &NativeWindow, action: WindowAction) -> anyhow::Result<Bounds> {
    let action = match action {
        WindowAction::Move(bounds) if !window.is_popup() => WindowAction::Move(bounds.fit_inside(work_area()?)),
        other => other,
    };
    let deadline = Instant::now() + WINDOW_ACTION_MATCH_TIMEOUT;
    let window_id = window.id;
    loop {
        // Refresh the snapshot because bounds and title can change while Accessibility exposes the new window.
        let snapshot = list_windows(&[window.pid])?;
        let current = snapshot
            .iter()
            .find(|current| current.id == window_id)
            .context("window closed before the action could be applied")?;
        if window_action_once(&snapshot, current, action)? {
            return Ok(current.bounds);
        }
        if Instant::now() >= deadline {
            bail!("no Accessibility window matches window {window_id}");
        }
        tokio::time::sleep(WINDOW_ACTION_MATCH_INTERVAL.min(deadline.saturating_duration_since(Instant::now()))).await;
    }
}

pub(crate) fn fit_window(window: &NativeWindow, area: Bounds) -> anyhow::Result<()> {
    let bounds = window.bounds.fit_inside(area);
    if bounds == window.bounds {
        return Ok(());
    }
    // Recheck against the full process snapshot, not just the windows that fit in the RAIL list.
    let snapshot = list_windows(&[window.pid])?;
    let Some(current) = snapshot
        .iter()
        .find(|w| w.id == window.id && w.bounds == window.bounds && !w.minimized)
    else {
        return Ok(());
    };
    ensure!(
        window_action_once(&snapshot, current, WindowAction::Move(bounds))?,
        "no matching Accessibility window"
    );
    Ok(())
}

fn window_action_once(snapshot: &[NativeWindow], window: &NativeWindow, action: WindowAction) -> anyhow::Result<bool> {
    ensure!(
        Permissions::query().accessibility,
        "Accessibility permission is not granted"
    );
    // SAFETY: creating an application element has no preconditions.
    let app = unsafe { AXUIElement::new_application(window.pid) };
    if action == WindowAction::Raise {
        limit_activation_wait(&app)?;
    }
    // AppKit exposes a focused sheet through AXFocusedWindow but not necessarily through AXWindows.
    // Waiting for it in AXWindows stalls input each time mstsc echoes activation.
    if action == WindowAction::Raise
        && is_active(window.pid)
        && let Ok(focused) = ax_attribute(&app, "AXFocusedWindow")
        && let Some(sheet) = focused.downcast_ref::<AXUIElement>()
        && ax_string(sheet, "AXRole").as_deref() == Some("AXSheet")
        && let Some(index) = unique_window(snapshot, window.pid, ax_bounds(sheet)?, || ax_string(sheet, "AXTitle"))
        && snapshot[index].id == window.id
    {
        return Ok(true);
    }
    let windows = ax_attribute(&app, "AXWindows").context("read AXWindows")?;
    // SAFETY: AXWindows is a CFArray of AXUIElement.
    let windows: &CFArray<AXUIElement> = unsafe { &*(core::ptr::from_ref::<CFType>(&windows).cast()) };

    let mut matches = Vec::new();
    for element in windows.iter() {
        if action == WindowAction::Raise {
            limit_activation_wait(&element)?;
        }
        let ax = AxWindow::read(&element)?;
        if !ax.matches(window, snapshot) {
            continue;
        }
        ensure!(
            !snapshot
                .iter()
                .any(|other| other.id != window.id && ax.matches(other, snapshot)),
            "multiple native windows match the Accessibility element for window {}",
            window.id
        );
        matches.push(element);
    }
    let element = match matches.as_slice() {
        [element] => element,
        [] => return Ok(false),
        _ => bail!("{} Accessibility windows match window {}", matches.len(), window.id),
    };

    ensure!(console_active(), "console session is no longer active");
    match action {
        WindowAction::Raise => {
            activate(window.pid)?;
            ax_perform(element, "AXRaise")?;
            // Raising changes stacking, but some apps keep routing keys to the old main document.
            // Sheets and floating panels must not replace their owner's main window.
            if !window.is_popup() && !window.minimized {
                if let Err(error) = ax_set_bool(element, "AXMain", true) {
                    tracing::debug!(%error, "Window declined AXMain");
                }
                if let Err(error) = ax_set(&app, "AXMainWindow", element) {
                    tracing::debug!(%error, "Application declined AXMainWindow");
                }
            }
            Ok(())
        }
        WindowAction::Move(bounds) => ax_move(element, window.bounds, bounds),
        WindowAction::Maximize => {
            // AXZoomButton can enter a separate full-screen Space and hide the other published windows.
            let bounds = work_area()?;
            let mut resizable = 0;
            let size = CFString::from_static_str("AXSize");
            ax_check(
                // SAFETY: The element and attribute are valid and the output points to a writable Boolean.
                unsafe { element.is_attribute_settable(&size, NonNull::from(&mut resizable)) },
                "AXUIElementIsAttributeSettable",
            )?;
            ensure!(resizable != 0, "window is not resizable");
            if window.minimized {
                ax_set_bool(element, "AXMinimized", false)?;
            }
            ax_move(element, window.bounds, bounds)
        }
        WindowAction::Minimize => ax_set_bool(element, "AXMinimized", true),
        WindowAction::Restore => ax_set_bool(element, "AXMinimized", false),
        WindowAction::Close => ax_press_button(element, "AXCloseButton"),
    }?;
    Ok(true)
}

fn limit_activation_wait(element: &AXUIElement) -> anyhow::Result<()> {
    // SAFETY: The timeout is positive and applies only to this element.
    ax_check(
        unsafe { element.set_messaging_timeout(0.25) },
        "AXUIElementSetMessagingTimeout",
    )
}

fn ax_move(element: &AXUIElement, current: Bounds, bounds: Bounds) -> anyhow::Result<()> {
    ax_set_point(
        element,
        "AXPosition",
        CGPoint::new(f64::from(bounds.x), f64::from(bounds.y)),
    )?;
    // Fixed-size panels accept AXPosition but reject even a redundant AXSize write.
    if (bounds.width, bounds.height) != (current.width, current.height) {
        ax_set_size(
            element,
            "AXSize",
            CGSize::new(f64::from(bounds.width), f64::from(bounds.height)),
        )?;
    }
    Ok(())
}

fn ax_check(error: AXError, what: &str) -> anyhow::Result<()> {
    ensure!(error == AXError::Success, "{what} failed with AXError {}", error.0);
    Ok(())
}

fn ax_attribute(element: &AXUIElement, name: &'static str) -> anyhow::Result<CFRetained<CFType>> {
    let mut value: *const CFType = core::ptr::null();
    // SAFETY: `value` is a valid out pointer, and a successful call returns an owned reference.
    let error = unsafe { element.copy_attribute_value(&CFString::from_static_str(name), NonNull::from(&mut value)) };
    ax_check(error, name)?;
    let value = NonNull::new(value.cast_mut()).ok_or_else(|| anyhow!("{name} is empty"))?;
    // SAFETY: the copy rule transfers ownership of `value`.
    Ok(unsafe { CFRetained::from_raw(value) })
}

fn ax_value<T: Default>(element: &AXUIElement, name: &'static str, kind: AXValueType) -> anyhow::Result<T> {
    let value = ax_attribute(element, name)?;
    let value = value
        .downcast_ref::<AXValue>()
        .ok_or_else(|| anyhow!("{name} is not an AXValue"))?;
    let mut out = T::default();
    // SAFETY: `out` matches `kind`, so AXValueGetValue writes a value of its type.
    let ok = unsafe { value.value(kind, NonNull::from(&mut out).cast::<c_void>()) };
    ensure!(ok, "{name} has an unexpected value type");
    Ok(out)
}

fn ax_bounds(element: &AXUIElement) -> anyhow::Result<Bounds> {
    let position: CGPoint = ax_value(element, "AXPosition", AXValueType::CGPoint)?;
    let size: CGSize = ax_value(element, "AXSize", AXValueType::CGSize)?;
    Ok(Bounds {
        x: round_i32(position.x),
        y: round_i32(position.y),
        width: round_u32(size.width),
        height: round_u32(size.height),
    })
}

fn ax_string(element: &AXUIElement, name: &'static str) -> Option<String> {
    let value = ax_attribute(element, name).ok()?;
    value.downcast_ref::<CFString>().map(ToString::to_string)
}

fn ax_set(element: &AXUIElement, name: &'static str, value: &CFType) -> anyhow::Result<()> {
    // SAFETY: `value` is a valid CF object of the attribute's type.
    let error = unsafe { element.set_attribute_value(&CFString::from_static_str(name), value) };
    ax_check(error, name)
}

fn ax_set_point(element: &AXUIElement, name: &'static str, mut point: CGPoint) -> anyhow::Result<()> {
    // SAFETY: `point` is a CGPoint, as the type tag says.
    let value = unsafe { AXValue::new(AXValueType::CGPoint, NonNull::from(&mut point).cast()) }
        .ok_or_else(|| anyhow!("create {name} value"))?;
    ax_set(element, name, &value)
}

fn ax_set_size(element: &AXUIElement, name: &'static str, mut size: CGSize) -> anyhow::Result<()> {
    // SAFETY: `size` is a CGSize, as the type tag says.
    let value = unsafe { AXValue::new(AXValueType::CGSize, NonNull::from(&mut size).cast()) }
        .ok_or_else(|| anyhow!("create {name} value"))?;
    ax_set(element, name, &value)
}

fn ax_set_bool(element: &AXUIElement, name: &'static str, value: bool) -> anyhow::Result<()> {
    ax_set(element, name, CFBoolean::new(value))
}

fn ax_perform(element: &AXUIElement, action: &'static str) -> anyhow::Result<()> {
    // SAFETY: the action name is a valid CFString.
    let error = unsafe { element.perform_action(&CFString::from_static_str(action)) };
    ax_check(error, action)
}

fn ax_press_button(element: &AXUIElement, button: &'static str) -> anyhow::Result<()> {
    let button_element = ax_attribute(element, button)?;
    let button_element = button_element
        .downcast_ref::<AXUIElement>()
        .ok_or_else(|| anyhow!("{button} is not an element"))?;
    ax_perform(button_element, "AXPress")
}

/// A mouse button the server injects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Button {
    Left,
    Right,
    Middle,
}

impl Button {
    pub(crate) const fn bit(self) -> u8 {
        match self {
            Self::Left => 1,
            Self::Right => 2,
            Self::Middle => 4,
        }
    }
}

/// Injected input, in global display points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum InputEvent {
    Move {
        x: f64,
        y: f64,
    },
    Button {
        x: f64,
        y: f64,
        button: Button,
        pressed: bool,
    },
    Scroll {
        pointer: (u16, u16),
        vertical: i32,
        horizontal: i32,
    },
    Key {
        keycode: u16,
        pressed: bool,
    },
    Unicode {
        units: [u16; 2],
        len: usize,
        pressed: bool,
    },
}

/// Posts `event` to the session's event stream.
pub(crate) fn post_input(
    event: InputEvent,
    pressed_buttons: &mut u8,
    click_count: u32,
    modifiers: Option<CGEventFlags>,
    release_flags: Option<&mut CGEventFlags>,
) -> anyhow::Result<()> {
    ensure!(
        Permissions::query().post_events,
        "event posting permission is not granted"
    );
    let button_state = match event {
        InputEvent::Button { button, pressed, .. } => Some((button.bit(), pressed)),
        _ => None,
    };
    let created = match event {
        InputEvent::Move { x, y } => {
            let kind = match *pressed_buttons {
                b if b & 1 != 0 => CGEventType::LeftMouseDragged,
                b if b & 2 != 0 => CGEventType::RightMouseDragged,
                b if b & 4 != 0 => CGEventType::OtherMouseDragged,
                _ => CGEventType::MouseMoved,
            };
            CGEvent::new_mouse_event(None, kind, CGPoint::new(x, y), CGMouseButton::Left)
        }
        InputEvent::Button { x, y, button, pressed } => {
            let (kind, cg_button) = match (button, pressed) {
                (Button::Left, true) => (CGEventType::LeftMouseDown, CGMouseButton::Left),
                (Button::Left, false) => (CGEventType::LeftMouseUp, CGMouseButton::Left),
                (Button::Right, true) => (CGEventType::RightMouseDown, CGMouseButton::Right),
                (Button::Right, false) => (CGEventType::RightMouseUp, CGMouseButton::Right),
                (Button::Middle, true) => (CGEventType::OtherMouseDown, CGMouseButton::Center),
                (Button::Middle, false) => (CGEventType::OtherMouseUp, CGMouseButton::Center),
            };
            CGEvent::new_mouse_event(None, kind, CGPoint::new(x, y), cg_button)
        }
        InputEvent::Scroll {
            pointer: (x, y),
            vertical,
            horizontal,
        } => {
            let event = CGEvent::new_scroll_wheel_event2(None, CGScrollEventUnit::Pixel, 2, vertical, horizontal, 0);
            if let Some(event) = &event {
                CGEvent::set_location(Some(event), CGPoint::new(f64::from(x), f64::from(y)));
            }
            event
        }
        InputEvent::Key { keycode, pressed } => CGEvent::new_keyboard_event(None, keycode, pressed),
        InputEvent::Unicode { units, len, pressed } => {
            let event = CGEvent::new_keyboard_event(None, 0, pressed);
            if let Some(event) = &event {
                // SAFETY: `units` holds at least `len` UTF-16 code units.
                unsafe {
                    CGEvent::keyboard_set_unicode_string(Some(event), u64::try_from(len).unwrap_or(0), units.as_ptr())
                };
            }
            event
        }
    };
    let event = created.ok_or_else(|| anyhow!("macOS could not create the input event"))?;
    ensure!(console_active(), "console session is no longer active");
    if let Some((bit, pressed)) = button_state {
        CGEvent::set_integer_value_field(Some(&event), CGEventField::MouseEventClickState, i64::from(click_count));
        if pressed {
            *pressed_buttons |= bit;
        } else {
            *pressed_buttons &= !bit;
        }
    }
    if let Some(flags) = modifiers {
        // UNTESTED: Check Ctrl+C and Ctrl+click in a published app to verify that it honors
        // event-local Command without changing the console's held modifier keys.
        CGEvent::set_flags(Some(&event), flags);
    }
    if let Some(flags) = release_flags {
        // Quartz can snapshot modifiers before an earlier key-up takes effect.
        // A disconnect release must never reassert a modifier already released in this batch.
        *flags &= CGEvent::flags(Some(&event));
        CGEvent::set_flags(Some(&event), *flags);
    }
    CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
    Ok(())
}

/// Captured pixels as B, G, R, X bytes per pixel with no row padding.
pub(crate) struct Capture {
    pub(crate) id: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) bgrx: Vec<u8>,
}

enum CaptureEvent {
    Selected(usize),
    Image(Option<Capture>),
    Failed(anyhow::Error),
}

enum Source {
    Windows(Vec<(u32, i32, Bounds)>, Weak<WindowStream>),
    Desktop {
        id: u32,
        width: u16,
        height: u16,
        show_cursor: bool,
    },
}

pub(crate) async fn capture_desktop(id: u32, width: u16, height: u16, show_cursor: bool) -> anyhow::Result<Capture> {
    let mut images = capture_batch(
        || {
            start_capture(Source::Desktop {
                id,
                width,
                height,
                show_cursor,
            })
        },
        CAPTURE_TIMEOUT,
    )
    .await?;
    let image = images.pop().context("desktop image unavailable")?;
    ensure!(
        (image.width, image.height) == (u32::from(width), u32::from(height)),
        "desktop image dimensions changed"
    );
    Ok(image)
}

/// Captures each window in `targets` at its size in points.
///
/// Fails as a whole when Screen Recording permission is missing; individual windows that disappear are omitted.
pub(crate) async fn capture_windows(
    mut targets: Vec<(u32, i32, Bounds)>,
    stream: Weak<WindowStream>,
) -> anyhow::Result<Vec<Capture>> {
    let deadline = tokio::time::Instant::now() + CAPTURE_TIMEOUT;
    let live = stream.upgrade().and_then(|stream| {
        let index = targets.iter().position(|&target| stream.matches(target))?;
        stream.has_sample().then(|| targets.remove(index))
    });
    let mut images = if targets.is_empty() {
        Vec::new()
    } else {
        capture_batch(
            || start_capture(Source::Windows(targets.clone(), Weak::clone(&stream))),
            CAPTURE_TIMEOUT,
        )
        .await?
    };
    // A newer frame may have arrived while the other windows were taking screenshots.
    if let Some(target) = live {
        if is_active(target.1)
            && let Some(image) = stream.upgrade().and_then(|stream| stream.take())
        {
            tracing::trace!(id = image.id, "Using live window frame");
            images.push(image);
        } else {
            let fallback = capture_batch(
                || start_capture(Source::Windows(vec![target], Weak::clone(&stream))),
                deadline.saturating_duration_since(tokio::time::Instant::now()),
            )
            .await?;
            images.extend(fallback);
        }
    }
    ensure!(
        console_active() && CGPreflightScreenCaptureAccess(),
        "active console and Screen Recording permission required"
    );
    Ok(images)
}

fn start_capture(source: Source) -> mpsc::UnboundedReceiver<CaptureEvent> {
    // INVARIANT: One discovery result and at most one callback per target can enter this queue.
    // The receiver owns completed pixels so a stalled callback cannot retain them after timeout.
    let (tx, rx) = mpsc::unbounded_channel();
    if !console_active() || !CGPreflightScreenCaptureAccess() {
        let _ = tx.send(CaptureEvent::Failed(anyhow!(
            "active console and Screen Recording permission required"
        )));
        return rx;
    }
    let windows_only = matches!(source, Source::Windows(..));
    let handler = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut objc2_foundation::NSError| {
            if tx.is_closed() {
                return;
            }
            // SAFETY: the completion handler receives either a valid content object or an error.
            let Some(content) = (unsafe { content.as_ref() }) else {
                // SAFETY: a null content comes with either a valid error or null.
                let message = unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string());
                let _ = tx.send(CaptureEvent::Failed(anyhow!(
                    "shareable content unavailable: {}",
                    message.unwrap_or_default()
                )));
                return;
            };
            let display_id = match &source {
                Source::Windows(..) => CGMainDisplayID(),
                Source::Desktop { id, .. } => *id,
            };
            // SAFETY: These are valid display objects from the shareable content.
            let Some(display) = (unsafe { content.displays() })
                .iter()
                .find(|display| unsafe { display.displayID() } == display_id)
            else {
                let _ = tx.send(CaptureEvent::Failed(anyhow!("main display unavailable for capture")));
                return;
            };
            let (targets, stream) = match &source {
                Source::Desktop {
                    width,
                    height,
                    show_cursor,
                    ..
                } => {
                    if tx.send(CaptureEvent::Selected(1)).is_err() {
                        return;
                    }
                    // SAFETY: The display comes from this snapshot, and the exclusion list is empty.
                    let filter = unsafe {
                        SCContentFilter::initWithDisplay_excludingWindows(
                            SCContentFilter::alloc(),
                            &display,
                            &NSArray::new(),
                        )
                    };
                    let config = stream_config(usize::from(*width), usize::from(*height), *show_cursor);
                    request_image(&tx, display_id, &filter, &config, Weak::new());
                    return;
                }
                Source::Windows(targets, stream) => (targets, stream),
            };
            // SAFETY: `content` is a valid shareable-content object for the duration of the handler.
            let windows = unsafe { content.windows() };
            let selected: Vec<(Retained<SCWindow>, i32, Bounds)> = targets
                .iter()
                .filter_map(|&(id, pid, bounds)| {
                    windows
                        .iter()
                        // SAFETY: The window comes from this shareable-content snapshot.
                        .find(|window| unsafe { window.windowID() } == id)
                        // A window number can change hands since CoreGraphics enumerated it.
                        .filter(|window| {
                            // SAFETY: The window is retained while querying its owner.
                            let owner = unsafe { window.owningApplication() };
                            // SAFETY: The returned owner is retained for this call.
                            owner.is_some_and(|app| unsafe { app.processID() } == pid)
                        })
                        .map(|window| (window, pid, bounds))
                })
                .collect();
            if tx.send(CaptureEvent::Selected(selected.len())).is_err() || selected.is_empty() {
                return;
            }
            for (window, pid, bounds) in selected {
                if tx.is_closed() {
                    return;
                }
                // SAFETY: `window` is a valid SCWindow from the shareable content.
                let id = unsafe { window.windowID() };
                // SAFETY: as above.
                let frame = unsafe { window.frame() };
                // UNTESTED: Exclude other windows and children to keep their pixels out of this window's surface.
                // Recheck sheets, menus, unrelated occluders, and clipped bounds on a logged-in desktop after changes.
                // SAFETY: the display and window come from the same shareable-content snapshot.
                let filter = unsafe {
                    SCContentFilter::initWithDisplay_includingWindows(
                        SCContentFilter::alloc(),
                        &display,
                        &NSArray::from_slice(&[window.as_ref()]),
                    )
                };
                let config = stream_config(
                    usize::try_from(bounds.width).unwrap_or(usize::MAX),
                    usize::try_from(bounds.height).unwrap_or(usize::MAX),
                    false,
                );
                // SAFETY: The stream configuration is newly allocated.
                unsafe { config.setIgnoreShadowsDisplay(true) };
                // SAFETY: as above.
                unsafe { config.setIncludeChildWindows(false) };
                // SAFETY: the frame is in the main display's logical coordinate system.
                unsafe { config.setSourceRect(frame) };
                let live = stream.upgrade().filter(|live| live.matches((id, pid, bounds)));
                if let Some(live) = &live
                    && round_i32(frame.origin.x) == bounds.x
                    && round_i32(frame.origin.y) == bounds.y
                    && round_u32(frame.size.width) == bounds.width
                    && round_u32(frame.size.height) == bounds.height
                {
                    live.start(&filter, &config);
                }
                let live = live.as_ref().map(Arc::downgrade).unwrap_or_default();
                request_image(&tx, id, &filter, &config, live);
            }
        },
    );
    // SAFETY: the handler is valid for the call and copied by the framework.
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            windows_only,
            true,
            &handler,
        )
    };

    rx
}

fn stream_config(width: usize, height: usize, show_cursor: bool) -> Retained<SCStreamConfiguration> {
    // SAFETY: Creating and configuring a stream configuration has no preconditions.
    let config = unsafe { SCStreamConfiguration::new() };
    // SAFETY: As above.
    unsafe { config.setWidth(width) };
    // SAFETY: As above.
    unsafe { config.setHeight(height) };
    // SAFETY: As above.
    unsafe { config.setShowsCursor(show_cursor) };
    config
}

fn request_image(
    tx: &mpsc::UnboundedSender<CaptureEvent>,
    id: u32,
    filter: &SCContentFilter,
    config: &SCStreamConfiguration,
    stream: Weak<WindowStream>,
) {
    let tx = tx.clone();
    let on_image = RcBlock::new(move |image: *mut CGImage, error: *mut objc2_foundation::NSError| {
        if !tx.is_closed() {
            if let Some(stream) = stream.upgrade() {
                stream.snapshot();
            }
            // SAFETY: A non-null image is valid for the duration of the callback.
            let capture = unsafe { image.as_ref() }.and_then(|image| image_to_bgrx(id, image));
            if capture.is_none() {
                // SAFETY: A non-null error is valid for the duration of the callback.
                let error = unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string());
                tracing::debug!(id, ?error, "Capture image unavailable");
            }
            let _ = tx.send(CaptureEvent::Image(capture));
        }
    });
    // SAFETY: The filter, configuration, and handler are valid for the call.
    unsafe {
        SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(filter, config, Some(&on_image));
    }
}

async fn capture_batch(
    mut start: impl FnMut() -> mpsc::UnboundedReceiver<CaptureEvent>,
    timeout: Duration,
) -> anyhow::Result<Vec<Capture>> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut rx = start();
    let mut retried = false;
    let mut captures = Vec::new();
    let mut remaining = None;
    while remaining != Some(0) {
        let Some(event) = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .with_context(|| match remaining {
                None => "capture timed out during shareable-content discovery".to_owned(),
                Some(count) => format!("capture timed out waiting for image callbacks (pending: {count})"),
            })?
        else {
            // ScreenCaptureKit released the completion blocks without calling them.
            // Retry a fresh snapshot once within the original deadline, never a partial batch.
            ensure!(!retried, "capture abandoned twice (pending: {remaining:?})");
            ensure!(
                tokio::time::Instant::now() < deadline,
                "capture deadline expired before retry"
            );
            tracing::warn!(?remaining, "Capture callbacks abandoned; retrying discovery");
            retried = true;
            captures.clear();
            remaining = None;
            rx = start();
            continue;
        };
        match event {
            CaptureEvent::Failed(error) => return Err(error),
            CaptureEvent::Selected(count) => remaining = Some(count),
            CaptureEvent::Image(image) => {
                captures.extend(image);
                *remaining.as_mut().context("image arrived before window discovery")? -= 1;
            }
        }
    }
    Ok(captures)
}

fn image_to_bgrx(id: u32, image: &CGImage) -> Option<Capture> {
    let width = CGImage::width(Some(image));
    let height = CGImage::height(Some(image));
    let stride = CGImage::bytes_per_row(Some(image));
    if CGImage::bits_per_pixel(Some(image)) != 32 || width == 0 || height == 0 {
        return None;
    }
    let provider = CGImage::data_provider(Some(image))?;
    let data = CGDataProvider::data(Some(&provider))?;
    let mut bytes = data.to_vec();
    let row = width.checked_mul(4)?;
    if stride < row || bytes.len() < stride.checked_mul(height)? {
        return None;
    }
    // ScreenCaptureKit produces 32-bit little-endian BGRA, which is the byte order of the EGFX XRGB format.
    if row != stride {
        for y in 1..height {
            bytes.copy_within(y * stride..y * stride + row, y * row);
        }
    }
    bytes.truncate(row * height);
    Some(Capture {
        id,
        width: u32::try_from(width).ok()?,
        height: u32::try_from(height).ok()?,
        bgrx: bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // oracle: reference CGSession.h and the Parallels guest's logged-in Quartz session (501, true, true)
    #[test]
    fn only_the_logged_in_console_owner_can_serve() {
        let keys = [
            ns_string!("kCGSSessionUserIDKey"),
            ns_string!("kCGSSessionOnConsoleKey"),
            ns_string!("kCGSessionLoginDoneKey"),
        ];
        let session = |uid, foreground, logged_in| {
            NSDictionary::<NSString, objc2::runtime::AnyObject>::from_slices(
                &keys,
                &[
                    &NSNumber::new_u32(uid),
                    &NSNumber::new_bool(foreground),
                    &NSNumber::new_bool(logged_in),
                ],
            )
        };
        let active = session(501, true, true);
        assert!(owns_console(&active, 501));
        assert!(!owns_console(&active, 502));
        assert!(!owns_console(&session(501, false, true), 501));
        assert!(!owns_console(&session(501, true, false), 501));
        assert!(!owns_console(&session(0, true, true), 0));
        assert!(!owns_console(&NSDictionary::new(), 501));
    }

    // oracle: mutant a missing callback ends the session or mixes stale pixels into the next batch
    #[tokio::test]
    async fn abandoned_capture_restarts_once_without_partial_pixels() {
        let mut attempts = 0;
        let captures = capture_batch(
            || {
                attempts += 1;
                let (tx, rx) = mpsc::unbounded_channel();
                tx.send(CaptureEvent::Selected(2)).unwrap();
                tx.send(CaptureEvent::Image(Some(Capture {
                    id: attempts,
                    width: 1,
                    height: 1,
                    bgrx: vec![0; 4],
                })))
                .unwrap();
                if attempts == 2 {
                    tx.send(CaptureEvent::Image(None)).unwrap();
                }
                rx
            },
            CAPTURE_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(captures.iter().map(|image| image.id).collect::<Vec<_>>(), [2]);
    }

    // oracle: mutant repeated abandonment spins until the capture deadline
    #[tokio::test]
    async fn repeated_abandonment_stops_after_one_retry() {
        let mut attempts = 0;
        let result = capture_batch(
            || {
                attempts += 1;
                assert!(attempts <= 2);
                mpsc::unbounded_channel().1
            },
            CAPTURE_TIMEOUT,
        )
        .await;
        assert!(result.is_err());
        assert_eq!(attempts, 2);
    }

    // oracle: mutant a stalled callback retains a partial batch and accepts late images after timeout
    #[tokio::test]
    async fn stalled_batch_discards_pixels_and_rejects_late_callbacks() {
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(CaptureEvent::Selected(3)).unwrap();
        tx.send(CaptureEvent::Image(Some(Capture {
            id: 1,
            width: 1,
            height: 1,
            bgrx: vec![0; 4],
        })))
        .unwrap();
        tx.send(CaptureEvent::Image(None)).unwrap();
        let mut receiver = Some(rx);
        let Err(error) = capture_batch(|| receiver.take().unwrap(), Duration::ZERO).await else {
            panic!("a partial batch was returned");
        };
        assert!(error.to_string().contains("pending: 1"));
        assert!(tx.send(CaptureEvent::Image(None)).is_err());
    }

    // oracle: reference TextEdit in mstsc at (947,281) overran the Mac work area by just 37 and 20 points.
    #[test]
    fn releasing_beyond_the_edge_only_corrects_the_overflow() {
        let area = Bounds {
            x: 0,
            y: 30,
            width: 1728,
            height: 686,
        };
        let document = Bounds {
            x: 947,
            y: 281,
            width: 818,
            height: 455,
        };
        assert_eq!(
            document.fit_inside(area),
            Bounds {
                x: 910,
                y: 261,
                ..document
            }
        );
    }

    // oracle: reference TextEdit at (1443,684) had its bottom-right pixel outside the Mac work area.
    #[test]
    fn offscreen_document_keeps_its_size_and_reachable_resize_corner() {
        let area = Bounds {
            x: 0,
            y: 30,
            width: 1728,
            height: 686,
        };
        let document = Bounds {
            x: 1443,
            y: 684,
            width: 603,
            height: 505,
        };
        let fitted = document.fit_inside(area);
        assert_eq!((fitted.width, fitted.height), (603, 505));
        assert!((0..=1125).contains(&fitted.x));
        assert!((30..=211).contains(&fitted.y));
        assert_eq!(fitted.fit_inside(area), fitted);
    }

    // oracle: reference a 900-point-wide work area to the right of a 60-point Dock
    #[test]
    fn oversized_window_keeps_the_axis_that_already_fits() {
        let area = Bounds {
            x: 60,
            y: 30,
            width: 900,
            height: 700,
        };
        let document = Bounds {
            x: -200,
            y: 80,
            width: 1200,
            height: 400,
        };
        assert_eq!(
            document.fit_inside(area),
            Bounds {
                x: 60,
                width: 900,
                ..document
            }
        );
    }

    fn red_corner() -> CFRetained<CGImage> {
        let space = CGColorSpace::new_device_rgb().unwrap();
        // SAFETY: A null data pointer requests a CoreGraphics-owned buffer.
        let canvas = unsafe {
            CGBitmapContextCreate(
                core::ptr::null_mut(),
                16,
                16,
                8,
                64,
                Some(&space),
                CGImageAlphaInfo::PremultipliedLast.0,
            )
        }
        .unwrap();
        CGContext::clear_rect(
            Some(&canvas),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(16.0, 16.0)),
        );
        CGContext::set_rgb_fill_color(Some(&canvas), 1.0, 0.0, 0.0, 1.0);
        CGContext::fill_rect(
            Some(&canvas),
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(1.0, 1.0)),
        );
        objc2_core_graphics::CGBitmapContextCreateImage(Some(&canvas)).unwrap()
    }

    // oracle: reference a red lower-left pixel on an otherwise transparent 16-by-16 CoreGraphics canvas
    #[test]
    fn icon_color_and_mask_start_at_the_lower_left() {
        let image = red_corner();
        let icon = render_icon(&image, 16).unwrap();
        assert_eq!(&icon.bits_color[..8], &[0, 0, 255, 255, 0, 0, 0, 0]);
        // oracle: spec MS-RDPERP §4.1.1.3 shows a 64-byte mask for a 16x16, 32-bpp icon.
        assert_eq!(icon.bits_mask.len(), 64);
        assert_eq!(&icon.bits_mask[..6], &[0x7f, 0xff, 0, 0, 0xff, 0xff]);
    }

    // oracle: spec MS-RDPBCGR §2.2.9.1.1.4.4 and §2.2.9.1.1.4.5, bottom-up pixels and top-left hotspot
    #[test]
    fn cursor_preserves_color_and_scales_the_hotspot_with_the_image() {
        let shape = render_cursor(&red_corner(), CGSize::new(64.0, 32.0), CGPoint::new(12.0, 8.0)).unwrap();
        assert_eq!((shape.width, shape.height), (32, 16));
        assert_eq!((shape.hot_x, shape.hot_y), (6, 4));
        assert_eq!(&shape.data[..4], &[0, 0, 255, 255]);
        assert_eq!(&shape.data[15 * 32 * 4..][..4], &[0; 4]);
    }

    // oracle: reference AppKit sheet 2089 on document 1324, coincident with document 1378
    #[test]
    fn overlapping_documents_require_a_unique_known_sheet_parent() {
        let main = NativeWindow {
            id: 1324,
            pid: 11436,
            owner: None,
            layer: 0,
            bounds: Bounds {
                x: 1050,
                y: 174,
                width: 640,
                height: 452,
            },
            minimized: false,
            title: Some("IronRDP Fixture Main".into()),
        };
        let second = NativeWindow {
            id: 1378,
            title: Some("IronRDP Fixture Second".into()),
            ..main
        };
        let mut windows = [second, main];
        let bounds = windows[0].bounds;
        let title = || Some("IronRDP Fixture Main".into());
        let parent = unique_window(&windows, 11436, bounds, title).unwrap();
        assert_eq!(windows[parent].id, 1324);

        // oracle: mutant missing or duplicate titles silently assign the sheet to the wrong document
        windows[0].title = None;
        assert_eq!(unique_window(&windows, 11436, bounds, title), None);
        windows[0].title = title();
        assert_eq!(unique_window(&windows, 11436, bounds, title), None);
    }

    // oracle: reference AppKit fixture windows 1499 and 1503, only 1503 miniaturized at identical bounds
    #[test]
    fn visible_window_cannot_keep_a_closed_twin_alive() {
        let visible = NativeWindow {
            id: 1499,
            pid: 1,
            owner: None,
            layer: 0,
            bounds: Bounds {
                x: 760,
                y: 174,
                width: 640,
                height: 452,
            },
            minimized: false,
            title: Some("IronRDP Fixture Second".into()),
        };
        let twin = NativeWindow {
            id: 1503,
            minimized: true,
            ..visible.clone()
        };
        let snapshot = [visible, twin];
        let mut ax = AxWindow {
            bounds: snapshot[0].bounds,
            title: snapshot[0].title.clone(),
            minimized: Some(false),
        };
        assert!(ax.matches(&snapshot[0], &snapshot));
        assert!(!ax.matches(&snapshot[1], &snapshot));
        ax.minimized = Some(true);
        assert!(!ax.matches(&snapshot[0], &snapshot));
        assert!(ax.matches(&snapshot[1], &snapshot));
    }
}
