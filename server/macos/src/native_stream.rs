use std::sync::{Arc, Mutex, Once, Weak};

use anyhow::{Context as _, anyhow, bail, ensure};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AnyThread as _, DefinedClass as _, define_class, msg_send};
use objc2_core_foundation::CFArray;
use objc2_core_graphics::CGPreflightScreenCaptureAccess;
use objc2_core_media::CMSampleBuffer;
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetDataSize,
    CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress,
    CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVPixelFormatType_32BGRA, kCVReturnSuccess,
};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSNumber, NSObject, NSObjectProtocol, NSString, ns_string};
use objc2_screen_capture_kit::{
    SCCaptureResolutionType, SCContentFilter, SCFrameStatus, SCShareableContent, SCStream, SCStreamDelegate,
    SCStreamFrameInfoContentRect, SCStreamFrameInfoDisplayTime, SCStreamFrameInfoScaleFactor, SCStreamFrameInfoStatus,
    SCStreamOutput, SCStreamOutputType,
};

use super::{Bounds, Capture, console_active, number, round_u32, stream_config};

pub(crate) struct WindowStream {
    id: u32,
    pid: i32,
    width: u32,
    height: u32,
    discovery: Once,
    frames: Mutex<Frames>,
    running: Mutex<Option<Running>>,
}

struct Running {
    stream: Retained<SCStream>,
    _output: Retained<Output>,
}

// SAFETY: SCStream has no queue affinity.
// Only ownership moves from the discovery callback to the controller for shutdown.
// Output callbacks access the frame slot through a weak reference and a mutex.
unsafe impl Send for Running {}

impl Drop for Running {
    fn drop(&mut self) {
        // SAFETY: The stream and output are retained through the stop request.
        unsafe { self.stream.stopCaptureWithCompletionHandler(None) };
    }
}

impl WindowStream {
    pub(crate) fn new((id, pid, pixels): (u32, i32, Bounds)) -> Arc<Self> {
        Arc::new(Self {
            id,
            pid,
            width: pixels.width,
            height: pixels.height,
            discovery: Once::new(),
            frames: Mutex::default(),
            running: Mutex::default(),
        })
    }

    pub(crate) fn matches(&self, (id, pid, pixels): (u32, i32, Bounds)) -> bool {
        self.id == id && self.pid == pid && self.width == pixels.width && self.height == pixels.height
    }

    pub(crate) fn take(&self) -> Option<Capture> {
        self.frames.lock().ok()?.latest.take()
    }

    pub(crate) fn failure(&self) -> Option<String> {
        self.frames.lock().ok()?.failure.clone()
    }

    fn failed(&self, reason: String) {
        if let Ok(mut frames) = self.frames.lock() {
            frames.failure.get_or_insert(reason);
            frames.latest = None;
        }
    }

    pub(crate) fn start_capture(self: &Arc<Self>) {
        self.discovery.call_once(|| {
            if !console_active() || !CGPreflightScreenCaptureAccess() {
                self.failed("active console and Screen Recording permission required".into());
                return;
            }
            let owner = Arc::downgrade(self);
            let handler = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
                let Some(owner) = owner.upgrade() else { return };
                // SAFETY: ScreenCaptureKit lends both nullable arguments to the callback.
                if let Some(error) = unsafe { error.as_ref() } {
                    owner.failed(format!("window discovery failed: {error}"));
                    return;
                }
                // SAFETY: A non-null content object lives until this callback returns.
                let Some(content) = (unsafe { content.as_ref() }) else {
                    owner.failed("shareable content unavailable".into());
                    return;
                };
                if let Err(error) = owner.start(content) {
                    owner.failed(error.to_string());
                }
            });
            // Include covered windows and leave visibility decisions to the controller.
            // SAFETY: ScreenCaptureKit copies the block, which owns only a weak reference.
            unsafe {
                SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
                    true, false, &handler,
                )
            };
        });
    }

    fn output(self: &Arc<Self>) -> Retained<Output> {
        let output = Output::alloc().set_ivars(Arc::downgrade(self));
        // SAFETY: The NSObject subclass has initialized ivars and inherits init.
        unsafe { msg_send![super(output), init] }
    }

    fn start(self: &Arc<Self>, content: &SCShareableContent) -> anyhow::Result<()> {
        ensure!(
            console_active() && CGPreflightScreenCaptureAccess(),
            "active console and Screen Recording permission required"
        );
        // SAFETY: The framework supplied this snapshot to the discovery callback.
        let windows = unsafe { content.windows() };
        let window = windows
            .iter()
            // SAFETY: The window belongs to this snapshot.
            .find(|window| unsafe { window.windowID() } == self.id)
            .context("window unavailable for capture")?;
        // SAFETY: The window is retained while querying its owner.
        let app = unsafe { window.owningApplication() }.context("window owner unavailable")?;
        // SAFETY: The application is retained while querying its process ID.
        ensure!(unsafe { app.processID() } == self.pid, "window owner changed");

        // UNTESTED: Verify on a logged-in Mac that covering a document, opening sheets or showing menus
        // never adds another window's pixels to its stream.
        // SAFETY: Only this window from the discovery snapshot belongs to the filter.
        let filter = unsafe { SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &window) };
        ensure!(self.width != 0 && self.height != 0, "empty window capture size");
        let config = stream_config(usize::try_from(self.width)?, usize::try_from(self.height)?, false);
        // SAFETY: The configuration is private until the stream is created.
        unsafe { config.setIgnoreShadowsSingleWindow(true) };
        // SAFETY: Children have independent streams.
        unsafe { config.setIncludeChildWindows(false) };
        // UNTESTED: Compare fine text at 200% with a Retina reference to detect upscaled point-sized capture.
        // SAFETY: Best requests backing detail before scaling into the requested pixel dimensions.
        unsafe { config.setCaptureResolution(SCCaptureResolutionType::Best) };
        // SAFETY: ScreenCaptureKit scales the entire independent window, including when upscaling.
        unsafe { config.setScalesToFit(true) };
        // SAFETY: Independently rounded dimensions must fill the surface without letterboxing.
        unsafe { config.setPreservesAspectRatio(false) };
        // SAFETY: This configuration belongs to the selected window and is not in use yet.
        unsafe { config.setPixelFormat(kCVPixelFormatType_32BGRA) };
        // SAFETY: Three buffers allow capture, delivery, and a pending frame without a long backlog.
        unsafe { config.setQueueDepth(3) };
        let output = self.output();
        // SAFETY: The filter and configuration belong to this window and we retain the delegate.
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &config,
                Some(ProtocolObject::from_ref(&*output)),
            )
        };
        let queue = DispatchQueue::new("com.devolutions.ironrdp.window", DispatchQueueAttr::SERIAL);
        // SAFETY: The serial queue delivers screen samples to the retained output.
        let result = unsafe {
            stream.addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*output),
                SCStreamOutputType::Screen,
                Some(&queue),
            )
        };
        result.map_err(|error| anyhow!("cannot add window stream output: {error}"))?;
        let owner = Arc::downgrade(self);
        let starting = stream.clone();
        let started = RcBlock::new(move |error: *mut NSError| {
            // SAFETY: A non-null error is valid until the callback returns.
            if let Some(error) = unsafe { error.as_ref() } {
                if let Some(owner) = owner.upgrade() {
                    owner.failed(format!("cannot start window stream: {error}"));
                }
            } else if owner.upgrade().is_none() {
                // A stop request can race startup if the client disconnects during discovery.
                // SAFETY: The block retains this stream until its successful start callback returns.
                unsafe { starting.stopCaptureWithCompletionHandler(None) };
            }
        });
        // UNTESTED: Close a window or disconnect during startup and check that its stream releases its buffers.
        // SAFETY: The stream has an output and ScreenCaptureKit copies the completion block.
        unsafe { stream.startCaptureWithCompletionHandler(Some(&started)) };
        let running = Running {
            stream,
            _output: output,
        };
        *self
            .running
            .lock()
            .map_err(|_| anyhow!("window stream lock poisoned"))? = Some(running);
        Ok(())
    }
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and the ivars are thread-safe.
    #[unsafe(super = NSObject)]
    #[name = "IronRDPWindowStreamOutput"]
    #[ivars = Weak<WindowStream>]
    struct Output;

    // SAFETY: NSObject supplies the required methods.
    unsafe impl NSObjectProtocol for Output {}

    // SAFETY: The selector and signature match SCStreamDelegate.
    unsafe impl SCStreamDelegate for Output {
        #[unsafe(method(stream:didStopWithError:))]
        fn stopped(&self, _stream: &SCStream, error: &NSError) {
            if let Some(owner) = self.ivars().upgrade() {
                owner.failed(format!("window stream stopped: {error}"));
            }
        }
    }

    // SAFETY: The selector and signature match SCStreamOutput.
    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn sample(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind == SCStreamOutputType::Screen
                && let Some(owner) = self.ivars().upgrade()
            {
                match read_sample(&owner, sample) {
                    Ok(Some((time, image))) => {
                        if let Ok(mut frames) = owner.frames.lock() {
                            frames.publish(time, image);
                        }
                    }
                    Ok(None) => {}
                    Err(error) => owner.failed(error.to_string()),
                }
            }
        }
    }
);

fn read_sample(owner: &WindowStream, sample: &CMSampleBuffer) -> anyhow::Result<Option<(u64, Capture)>> {
    // SAFETY: ScreenCaptureKit lends the sample for the duration of the output callback.
    if !unsafe { sample.is_valid() } {
        return Ok(None);
    }
    // SAFETY: The valid screen sample has an attachment dictionary for each image.
    let attachments = unsafe { sample.sample_attachments_array(false) }.context("missing stream frame metadata")?;
    // SAFETY: CFArray and CFDictionary are toll-free bridged and SCStreamFrameInfo keys are strings.
    let entries: &NSArray<NSDictionary<NSString, AnyObject>> =
        unsafe { &*core::ptr::from_ref::<CFArray>(&attachments).cast() };
    let info = entries.firstObject().context("missing stream frame info")?;
    // SAFETY: This is an immutable ScreenCaptureKit constant.
    let status = number(&info, unsafe { SCStreamFrameInfoStatus }).context("missing stream frame status")?;
    match SCFrameStatus(isize::try_from(status)?) {
        SCFrameStatus::Complete => {}
        SCFrameStatus::Stopped => bail!("window stream stopped"),
        _ => return Ok(None),
    }
    // SAFETY: This is an immutable ScreenCaptureKit constant.
    let time = number(&info, unsafe { SCStreamFrameInfoDisplayTime }).context("missing stream frame time")?;
    let content = content_rect(&info).context("invalid window content rectangle")?;
    ensure!(
        content.width == owner.width && content.height == owner.height,
        "window stream content is {}x{}, expected {}x{}",
        content.width,
        content.height,
        owner.width,
        owner.height
    );
    // SAFETY: A complete screen sample carries a CoreVideo pixel buffer.
    let buffer = unsafe { sample.image_buffer() }.context("missing window pixel buffer")?;
    let bgra = copy_pixels(&buffer, content).context("invalid window pixel buffer")?;
    Ok(Some((
        u64::try_from(time)?,
        Capture {
            id: owner.id,
            width: owner.width,
            height: owner.height,
            bgra,
        },
    )))
}

#[derive(Clone, Copy)]
struct PixelRect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

fn content_rect(info: &NSDictionary<NSString, AnyObject>) -> Option<PixelRect> {
    // SAFETY: The attachment keys are immutable ScreenCaptureKit constants.
    let scale = info.objectForKey(unsafe { SCStreamFrameInfoScaleFactor })?;
    let scale = scale.downcast::<NSNumber>().ok()?.doubleValue();
    if !(1.0..=4.0).contains(&scale) {
        return None;
    }
    // SAFETY: This is an immutable ScreenCaptureKit constant.
    let value = info.objectForKey(unsafe { SCStreamFrameInfoContentRect })?;
    let dict = value.downcast::<NSDictionary>().ok()?;
    // SAFETY: The CGRect dictionary has NSString keys and we check each value's class.
    let dict: &NSDictionary<NSString, AnyObject> = unsafe { &*Retained::as_ptr(&dict).cast() };
    // The rectangle is already scaled into surface points, not the window's original points.
    let pixels = |key: &NSString| {
        let value = dict.objectForKey(key)?.downcast::<NSNumber>().ok()?.doubleValue() * scale;
        (0.0..=f64::from(u32::MAX)).contains(&value).then(|| round_u32(value))
    };
    Some(PixelRect {
        x: pixels(ns_string!("X"))?,
        y: pixels(ns_string!("Y"))?,
        width: pixels(ns_string!("Width"))?,
        height: pixels(ns_string!("Height"))?,
    })
}

fn copy_pixels(buffer: &CVPixelBuffer, content: PixelRect) -> Option<Vec<u8>> {
    let x = usize::try_from(content.x).ok()?;
    let y = usize::try_from(content.y).ok()?;
    let width = usize::try_from(content.width).ok()?;
    let height = usize::try_from(content.height).ok()?;
    let bottom = y.checked_add(height)?;
    if CVPixelBufferGetPixelFormatType(buffer) != kCVPixelFormatType_32BGRA
        || CVPixelBufferGetWidth(buffer) < x.checked_add(width)?
        || CVPixelBufferGetHeight(buffer) < bottom
        || width == 0
        || height == 0
    {
        return None;
    }
    let row = width.checked_mul(4)?;
    let offset = x.checked_mul(4)?;
    let stride = CVPixelBufferGetBytesPerRow(buffer);
    let len = stride.checked_mul(bottom)?;
    if stride < offset.checked_add(row)? || CVPixelBufferGetDataSize(buffer) < len || isize::try_from(len).is_err() {
        return None;
    }
    let mut bytes = Vec::with_capacity(row * height);
    let flags = CVPixelBufferLockFlags::ReadOnly;
    // SAFETY: The retained buffer stays alive through the matching unlock.
    if unsafe { CVPixelBufferLockBaseAddress(buffer, flags) } != kCVReturnSuccess {
        return None;
    }
    let base = CVPixelBufferGetBaseAddress(buffer);
    if !base.is_null() {
        for line_index in y..bottom {
            // SAFETY: Each packed BGRA row fits in the checked read-locked allocation.
            let line = unsafe { base.cast::<u8>().add(line_index * stride + offset) };
            // SAFETY: Read only the initialized pixels, not the padding at the end of the row.
            bytes.extend_from_slice(unsafe { core::slice::from_raw_parts(line, row) });
        }
    }
    // SAFETY: No reference into the buffer escapes the read lock.
    let unlocked = unsafe { CVPixelBufferUnlockBaseAddress(buffer, flags) };
    (!base.is_null() && unlocked == kCVReturnSuccess).then_some(bytes)
}

#[derive(Default)]
struct Frames {
    display_time: u64,
    latest: Option<Capture>,
    failure: Option<String>,
}

impl Frames {
    fn publish(&mut self, time: u64, capture: Capture) {
        if self.failure.is_none() && self.display_time < time {
            self.display_time = time;
            self.latest = Some(capture);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(value: u8) -> Capture {
        Capture {
            id: 7,
            width: 2,
            height: 1,
            bgra: vec![value; 8],
        }
    }

    // oracle: mutant a retained ScreenCaptureKit output keeps the stream alive after disconnect
    #[test]
    fn a_pending_callback_does_not_keep_its_stream_alive() {
        let stream = WindowStream::new((7, 42, TARGET));
        let output = stream.output();
        let weak = Arc::downgrade(&stream);
        drop(stream);
        assert!(weak.upgrade().is_none());
        drop(output);
    }

    // oracle: reference CoreVideo packed BGRA with two four-byte pixels and four padding bytes per row
    #[test]
    fn a_stream_frame_contains_every_pixel_without_row_padding() {
        use core::ptr::NonNull;

        use objc2_core_foundation::CFRetained;
        use objc2_core_video::CVPixelBufferCreateWithBytes;

        let mut pixels = [
            1u8, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 0, 9, 10, 11, 12, 13, 14, 15, 16, 0, 0, 0, 0,
        ];
        let mut raw = core::ptr::null_mut();
        // SAFETY: The two twelve-byte rows outlive the buffer and raw is a valid out pointer.
        let result = unsafe {
            CVPixelBufferCreateWithBytes(
                None,
                2,
                2,
                kCVPixelFormatType_32BGRA,
                NonNull::from(&mut pixels).cast(),
                12,
                None,
                core::ptr::null_mut(),
                None,
                NonNull::from(&mut raw),
            )
        };
        assert_eq!(result, kCVReturnSuccess);
        // SAFETY: CoreVideo returned a new owned pixel buffer.
        let buffer = unsafe { CFRetained::from_raw(NonNull::new(raw).unwrap()) };
        let bounds = PixelRect {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
        };
        assert_eq!(copy_pixels(&buffer, bounds).unwrap(), (1..=16).collect::<Vec<u8>>());
        assert!(copy_pixels(&buffer, PixelRect { x: 1, ..bounds }).is_none());

        // oracle: reference the bottom-right pixel of the same image at two pixels per point
        let half = NSNumber::new_f64(0.5);
        let rect = NSDictionary::<NSString, NSNumber>::from_slices(
            &[
                ns_string!("X"),
                ns_string!("Y"),
                ns_string!("Width"),
                ns_string!("Height"),
            ],
            &[&half, &half, &half, &half],
        );
        // SAFETY: Both keys are immutable ScreenCaptureKit constants.
        let key = unsafe { SCStreamFrameInfoContentRect };
        // SAFETY: As above.
        let scale = unsafe { SCStreamFrameInfoScaleFactor };
        let info = NSDictionary::<NSString, AnyObject>::from_slices(&[key, scale], &[&rect, &NSNumber::new_u32(2)]);
        let content = content_rect(&info).unwrap();
        assert_eq!(copy_pixels(&buffer, content).unwrap(), [13, 14, 15, 16]);
    }

    const TARGET: Bounds = Bounds {
        x: 0,
        y: 0,
        width: 2,
        height: 1,
    };

    // oracle: mutant moving an obscured document restarts its stream or a replacement inherits the old stream
    #[test]
    fn only_a_move_preserves_stream_identity() {
        let stream = WindowStream::new((7, 42, TARGET));
        let moved = Bounds {
            x: -810,
            y: 38,
            ..TARGET
        };
        assert!(stream.matches((7, 42, moved)));
        assert!(!stream.matches((8, 42, TARGET)));
        assert!(!stream.matches((7, 43, TARGET)));
        assert!(!stream.matches((7, 42, Bounds { width: 3, ..TARGET })));
        assert!(!stream.matches((7, 42, Bounds { height: 2, ..TARGET })));
    }

    // oracle: mutant a late sample revives a failed stream or masks the first failure
    #[test]
    fn a_stopped_stream_discards_pending_and_late_frames() {
        let stream = WindowStream::new((7, 42, TARGET));
        stream.frames.lock().unwrap().publish(10, frame(1));
        stream.failed("capture interrupted".into());
        stream.frames.lock().unwrap().publish(12, frame(2));
        stream.failed("stream stopped".into());
        assert_eq!(stream.failure().as_deref(), Some("capture interrupted"));
        assert!(stream.take().is_none());
    }

    // oracle: mutant the only complete frame of a static document expires during graphics backpressure
    #[test]
    fn a_slow_reader_gets_the_newest_complete_frame_once() {
        let stream = WindowStream::new((7, 42, TARGET));
        stream.frames.lock().unwrap().publish(10, frame(1));
        stream.frames.lock().unwrap().publish(14, frame(2));
        stream.frames.lock().unwrap().publish(12, frame(3));
        assert_eq!(stream.take().unwrap().bgra, [2; 8]);
        assert!(stream.take().is_none());
        assert!(stream.failure().is_none());
    }
}
