use std::sync::{Arc, Mutex, Weak};

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AnyThread as _, DefinedClass as _, define_class, msg_send};
use objc2_core_foundation::CFArray;
use objc2_core_media::{CMClock, CMSampleBuffer, CMTime};
use objc2_core_video::{
    CVGetCurrentHostTime, CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow,
    CVPixelBufferGetDataSize, CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVPixelFormatType_32BGRA,
    kCVReturnSuccess,
};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSObject, NSObjectProtocol, NSString};
use objc2_screen_capture_kit::{
    SCContentFilter, SCFrameStatus, SCStream, SCStreamConfiguration, SCStreamDelegate, SCStreamFrameInfoDisplayTime,
    SCStreamFrameInfoStatus, SCStreamOutput, SCStreamOutputType,
};

use super::{Bounds, Capture, number};

pub(crate) struct WindowStream {
    target: (u32, i32, Bounds),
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
    pub(crate) fn new(target: (u32, i32, Bounds)) -> Arc<Self> {
        Arc::new(Self {
            target,
            frames: Mutex::default(),
            running: Mutex::default(),
        })
    }

    pub(crate) fn matches(&self, target: (u32, i32, Bounds)) -> bool {
        self.target == target
    }

    pub(super) fn has_sample(&self) -> bool {
        self.frames.lock().is_ok_and(|frames| frames.latest.is_some())
    }

    pub(super) fn take(&self) -> Option<Capture> {
        // SAFETY: A tenth of a second is a valid time on the host clock.
        let interval = unsafe { CMTime::new(1, 10) };
        // SAFETY: The frame display time uses the same Mach clock as CoreVideo.
        let max_age = unsafe { CMClock::convert_host_time_to_system_units(interval) };
        self.frames.lock().ok()?.take(CVGetCurrentHostTime(), max_age)
    }

    pub(super) fn snapshot(&self) {
        // A sample may have been displayed before the screenshot but delivered afterwards.
        if let Ok(mut frames) = self.frames.lock() {
            frames.snapshot(CVGetCurrentHostTime());
        }
    }

    fn failed(&self, error: &NSError) {
        tracing::debug!(error = %error, "Window stream unavailable; using snapshots");
        if let Ok(mut frames) = self.frames.lock() {
            frames.failed = true;
            frames.latest = None;
        }
    }

    fn output(self: &Arc<Self>) -> Retained<Output> {
        let output = Output::alloc().set_ivars(Arc::downgrade(self));
        // SAFETY: The NSObject subclass has initialized ivars and inherits init.
        unsafe { msg_send![super(output), init] }
    }

    pub(super) fn start(self: &Arc<Self>, filter: &SCContentFilter, config: &SCStreamConfiguration) {
        let Ok(mut running) = self.running.lock() else { return };
        if running.is_some() || self.frames.lock().is_ok_and(|frames| frames.failed) {
            return;
        }
        let output = self.output();
        // SAFETY: This configuration belongs to the selected window and is not in use yet.
        unsafe { config.setPixelFormat(kCVPixelFormatType_32BGRA) };
        // SAFETY: Three buffers allow capture, delivery, and a pending frame without a long backlog.
        unsafe { config.setQueueDepth(3) };
        // SAFETY: The filter and configuration match the screenshot and we retain the delegate.
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                filter,
                config,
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
        if let Err(error) = result {
            self.failed(&error);
            return;
        }
        let owner = Arc::downgrade(self);
        let starting = stream.clone();
        let started = RcBlock::new(move |error: *mut NSError| {
            // SAFETY: A non-null error is valid until the callback returns.
            if let Some(error) = unsafe { error.as_ref() } {
                if let Some(owner) = owner.upgrade() {
                    owner.failed(error);
                }
            } else if owner.upgrade().is_none() {
                // A stop request can race startup if the client disconnects during discovery.
                // SAFETY: The block retains this stream until its successful start callback returns.
                unsafe { starting.stopCaptureWithCompletionHandler(None) };
            }
        });
        // UNTESTED: On a logged-in Mac, verify that switching windows or disconnecting stops
        // the old stream even when the first frame has not arrived yet.
        // SAFETY: The stream has an output and ScreenCaptureKit copies the completion block.
        unsafe { stream.startCaptureWithCompletionHandler(Some(&started)) };
        *running = Some(Running {
            stream,
            _output: output,
        });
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
                owner.failed(error);
            }
        }
    }

    // SAFETY: The selector and signature match SCStreamOutput.
    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn sample(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind == SCStreamOutputType::Screen
                && let Some(owner) = self.ivars().upgrade()
                && let Some((time, image)) = read_sample(sample, owner.target)
                && let Ok(mut frames) = owner.frames.lock()
            {
                frames.publish(time, image);
            }
        }
    }
);

fn read_sample(sample: &CMSampleBuffer, (id, _, bounds): (u32, i32, Bounds)) -> Option<(u64, Capture)> {
    // SAFETY: ScreenCaptureKit lends the sample for the duration of the output callback.
    if !unsafe { sample.is_valid() } {
        return None;
    }
    // SAFETY: The valid screen sample has an attachment dictionary for each image.
    let attachments = unsafe { sample.sample_attachments_array(false) }?;
    // SAFETY: CFArray and CFDictionary are toll-free bridged and SCStreamFrameInfo keys are strings.
    let entries: &NSArray<NSDictionary<NSString, AnyObject>> =
        unsafe { &*core::ptr::from_ref::<CFArray>(&attachments).cast() };
    let info = entries.firstObject()?;
    // SAFETY: This is an immutable ScreenCaptureKit constant.
    let status = number(&info, unsafe { SCStreamFrameInfoStatus })?;
    if isize::try_from(status).ok()? != SCFrameStatus::Complete.0 {
        return None;
    }
    // SAFETY: This is an immutable ScreenCaptureKit constant.
    let time = u64::try_from(number(&info, unsafe { SCStreamFrameInfoDisplayTime })?).ok()?;
    // SAFETY: A complete screen sample carries a CoreVideo pixel buffer.
    let buffer = unsafe { sample.image_buffer() }?;
    let bgrx = copy_pixels(&buffer, bounds)?;
    Some((
        time,
        Capture {
            id,
            width: bounds.width,
            height: bounds.height,
            bgrx,
        },
    ))
}

fn copy_pixels(buffer: &CVPixelBuffer, bounds: Bounds) -> Option<Vec<u8>> {
    let width = CVPixelBufferGetWidth(buffer);
    let height = CVPixelBufferGetHeight(buffer);
    if CVPixelBufferGetPixelFormatType(buffer) != kCVPixelFormatType_32BGRA
        || u32::try_from(width).ok()? != bounds.width
        || u32::try_from(height).ok()? != bounds.height
        || width == 0
        || height == 0
    {
        return None;
    }
    let row = width.checked_mul(4)?;
    let stride = CVPixelBufferGetBytesPerRow(buffer);
    let len = stride.checked_mul(height)?;
    if stride < row || CVPixelBufferGetDataSize(buffer) < len || isize::try_from(len).is_err() {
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
        for y in 0..height {
            // SAFETY: Each packed BGRA row fits in the checked read-locked allocation.
            let line = unsafe { base.cast::<u8>().add(y * stride) };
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
    failed: bool,
}

impl Frames {
    fn publish(&mut self, time: u64, capture: Capture) {
        if !self.failed && self.display_time < time {
            self.display_time = time;
            self.latest = Some(capture);
        }
    }

    fn snapshot(&mut self, time: u64) {
        self.display_time = time;
        self.latest = None;
    }

    fn take(&mut self, now: u64, max_age: u64) -> Option<Capture> {
        self.latest
            .take()
            .filter(|_| now.checked_sub(self.display_time).is_some_and(|age| age <= max_age))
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
            bgrx: vec![value; 8],
        }
    }

    // oracle: mutant a retained ScreenCaptureKit output keeps the stream alive after disconnect
    #[test]
    fn a_pending_callback_does_not_keep_its_stream_alive() {
        let bounds = Bounds {
            x: 0,
            y: 0,
            width: 2,
            height: 1,
        };
        let stream = WindowStream::new((7, 42, bounds));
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
        let bounds = Bounds {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
        };
        assert_eq!(copy_pixels(&buffer, bounds).unwrap(), (1..=16).collect::<Vec<u8>>());
        assert!(copy_pixels(&buffer, Bounds { width: 1, ..bounds }).is_none());
    }

    // oracle: mutant a delayed stream callback overwrites a newer screenshot with older pixels
    #[test]
    fn late_samples_cannot_undo_a_snapshot() {
        let mut stream = Frames::default();
        stream.snapshot(20);
        stream.publish(19, frame(1));
        assert!(stream.take(21, 10).is_none());
    }

    // oracle: mutant a backed-up graphics channel later replays queued or expired samples
    #[test]
    fn a_slow_reader_gets_only_the_newest_fresh_frame_once() {
        let mut stream = Frames::default();
        stream.publish(10, frame(1));
        stream.publish(14, frame(2));
        assert_eq!(stream.take(15, 10).unwrap().bgrx, [2; 8]);
        assert!(stream.take(16, 10).is_none());
        stream.publish(20, frame(3));
        assert!(stream.take(31, 10).is_none());
    }
}
