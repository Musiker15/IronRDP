//! Connection-scoped Unicode text redirection for the console pasteboard.

use core::time::Duration;
use std::sync::{Arc, Mutex};

use ironrdp_cliprdr::backend::{ClipboardMessage, CliprdrBackend, CliprdrBackendFactory};
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags, FileContentsRequest, FileContentsResponse,
    FormatDataRequest, FormatDataResponse, LockDataId, OwnedFormatDataResponse,
};
use ironrdp_core::{IntoOwned as _, impl_as_any};
use ironrdp_server::{CliprdrServerFactory, ServerEvent, ServerEventSender};
use objc2::rc::{Retained, autoreleasepool};
use objc2_app_kit::{NSPasteboard, NSPasteboardTypeFileURL, NSPasteboardTypeString};
use objc2_foundation::NSString;
use tokio::sync::{mpsc, oneshot};
use tracing::warn;

use crate::native;

const TEXT: ClipboardFormatId = ClipboardFormatId::CF_UNICODETEXT;
const MAX_TEXT_BYTES: usize = 1024 * 1024;
// Leave room to reject large copies without failing channel reassembly and disconnecting the desktop.
pub(crate) const MAX_MESSAGE_SIZE: usize = 8 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct Factory(Option<mpsc::UnboundedSender<ServerEvent>>);

impl ServerEventSender for Factory {
    fn set_sender(&mut self, sender: mpsc::UnboundedSender<ServerEvent>) {
        self.0 = Some(sender);
    }
}

impl CliprdrServerFactory for Factory {}

impl CliprdrBackendFactory for Factory {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        Box::new(Backend::new(
            self.0
                .clone()
                .expect("server installs the event sender before connecting"),
            &NSPasteboard::generalPasteboard(),
            native::console_active,
        ))
    }
}

#[derive(Debug, Default)]
struct Local {
    seen: isize,
    offered: bool,
}

#[derive(Debug)]
struct Channel {
    tx: mpsc::UnboundedSender<ServerEvent>,
    name: String,
    active: fn() -> bool,
    local: Mutex<Local>,
}

impl Channel {
    fn board(&self) -> Retained<NSPasteboard> {
        NSPasteboard::pasteboardWithName(&NSString::from_str(&self.name))
    }

    fn send(self: &Arc<Self>, message: ClipboardMessage) -> oneshot::Receiver<()> {
        let (completion, rx) = oneshot::channel();
        let channel = Arc::downgrade(self);
        let event = ServerEvent::ClipboardWithValidity {
            message,
            completion,
            is_current: Box::new(move || channel.upgrade().is_some_and(|channel| (channel.active)())),
        };
        if self.tx.send(event).is_err() {
            warn!("Clipboard event receiver closed");
        }
        rx
    }

    fn poll(self: &Arc<Self>) -> Option<oneshot::Receiver<()>> {
        let board = self.board();
        let mut local = self.local.lock().expect("pasteboard lock poisoned");
        let count = board.changeCount();
        if count == local.seen {
            return None;
        }
        local.seen = count;
        // Finder can offer filenames as strings alongside file URLs.
        // SAFETY: These are immutable AppKit pasteboard type constants.
        local.offered = board.types().is_some_and(|types| unsafe {
            types.containsObject(NSPasteboardTypeString) && !types.containsObject(NSPasteboardTypeFileURL)
        });
        let formats = if local.offered {
            vec![ClipboardFormat::new(TEXT)]
        } else {
            Vec::new()
        };
        Some(self.send(ClipboardMessage::SendInitiateCopy(formats)))
    }

    fn read(&self) -> Option<OwnedFormatDataResponse> {
        let board = self.board();
        let local = self.local.lock().expect("pasteboard lock poisoned");
        if !local.offered || local.seen != board.changeCount() {
            return None;
        }
        // SAFETY: This is the immutable AppKit plain-text type.
        let value = board.stringForType(unsafe { NSPasteboardTypeString })?;
        if MAX_TEXT_BYTES / 2 <= value.len_utf16() || local.seen != board.changeCount() {
            return None;
        }
        let text = value.to_string().replace("\r\n", "\n").replace('\n', "\r\n");
        if text.contains('\0') || MAX_TEXT_BYTES / 2 <= text.encode_utf16().count() {
            return None;
        }
        Some(FormatDataResponse::new_unicode_string(&text).into_owned())
    }
}

#[derive(Debug, Default)]
enum Paste {
    #[default]
    Idle,
    Requested(isize),
    // Format data replies have no ID, so drain the old reply before requesting the latest offer.
    Superseded(Option<isize>),
}

#[derive(Debug)]
struct Backend {
    channel: Arc<Channel>,
    poller: Option<tokio::task::JoinHandle<()>>,
    paste: Paste,
    writing: Option<oneshot::Receiver<()>>,
    #[cfg(test)]
    received: Option<mpsc::UnboundedSender<usize>>,
}

impl_as_any!(Backend);

impl Backend {
    fn new(tx: mpsc::UnboundedSender<ServerEvent>, board: &NSPasteboard, active: fn() -> bool) -> Self {
        Self {
            channel: Arc::new(Channel {
                tx,
                name: board.name().to_string(),
                active,
                local: Mutex::default(),
            }),
            poller: None,
            paste: Paste::Idle,
            writing: None,
            #[cfg(test)]
            received: None,
        }
    }

    fn request(&mut self, count: isize) {
        self.paste = Paste::Requested(count);
        drop(self.channel.send(ClipboardMessage::SendInitiatePaste(TEXT)));
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        if let Some(poller) = self.poller.take() {
            poller.abort();
        }
    }
}

impl CliprdrBackend for Backend {
    fn temporary_directory(&self) -> &str {
        ""
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::empty()
    }

    fn on_ready(&mut self) {
        if self.poller.is_some() || !(self.channel.active)() {
            return;
        }
        // Never advertise text copied before this connection.
        self.channel.local.lock().expect("pasteboard lock poisoned").seen = self.channel.board().changeCount();
        let weak = Arc::downgrade(&self.channel);
        self.poller = Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                let Some(channel) = weak.upgrade() else { return };
                if !(channel.active)() {
                    return;
                }
                let sent = autoreleasepool(|_| channel.poll());
                drop(channel);
                if let Some(sent) = sent
                    && sent.await.is_err()
                {
                    return;
                }
            }
        }));
    }

    fn on_request_format_list(&mut self) {}

    fn on_process_negotiated_capabilities(&mut self, _: ClipboardGeneralCapabilityFlags) {}

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        if self.poller.is_none() || !(self.channel.active)() {
            return;
        }
        let count = self.channel.board().changeCount();
        *self.channel.local.lock().expect("pasteboard lock poisoned") = Local {
            seen: count,
            offered: false,
        };
        let text = available_formats.iter().any(|format| format.id() == TEXT);
        if !matches!(self.paste, Paste::Idle) {
            self.paste = Paste::Superseded(text.then_some(count));
        } else if text {
            self.request(count);
        }
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        let busy = self
            .writing
            .as_mut()
            .is_some_and(|rx| matches!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
        let data = if !busy && request.format == TEXT && (self.channel.active)() {
            self.channel.read()
        } else {
            None
        };
        let sent = self.channel.send(ClipboardMessage::SendFormatData(
            data.unwrap_or_else(FormatDataResponse::new_error),
        ));
        if !busy {
            self.writing = Some(sent);
        }
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        if !(self.channel.active)() {
            return;
        }
        let board = self.channel.board();
        let count = board.changeCount();
        match core::mem::take(&mut self.paste) {
            Paste::Superseded(Some(next)) if next == count => return self.request(count),
            Paste::Requested(expected) if expected == count => {}
            _ => return,
        }
        let data = response.data();
        #[cfg(test)]
        if let Some(received) = &self.received {
            received.send(data.len()).unwrap();
        }
        if response.is_error()
            || MAX_TEXT_BYTES < data.len()
            || !data.len().is_multiple_of(2)
            || !data.ends_with(&[0, 0])
        {
            warn!("Refusing invalid or oversized clipboard text");
            return;
        }
        let Ok(text) = response.to_unicode_string() else {
            warn!("Refusing invalid clipboard Unicode");
            return;
        };
        // A client may include zero padding after the terminator.
        if data[text.encode_utf16().count() * 2..].iter().any(|&byte| byte != 0) {
            warn!("Refusing clipboard data after the text terminator");
            return;
        }
        let text = NSString::from_str(&text.replace("\r\n", "\n"));
        if count != board.changeCount() || !(self.channel.active)() {
            return;
        }
        board.clearContents();
        // SAFETY: This is the immutable AppKit plain-text type.
        if !board.setString_forType(&text, unsafe { NSPasteboardTypeString }) {
            warn!("Could not write clipboard text");
        }
        *self.channel.local.lock().expect("pasteboard lock poisoned") = Local {
            seen: board.changeCount(),
            offered: false,
        };
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        drop(self.channel.send(ClipboardMessage::SendFileContentsResponse(
            FileContentsResponse::new_error(request.stream_id),
        )));
    }

    fn on_file_contents_response(&mut self, _: FileContentsResponse<'_>) {}
    fn on_lock(&mut self, _: LockDataId) {}
    fn on_unlock(&mut self, _: LockDataId) {}
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) struct Board(Retained<NSPasteboard>);

    impl Drop for Board {
        fn drop(&mut self) {
            // SAFETY: Only this test owns the uniquely named pasteboard.
            unsafe { objc2::msg_send![&*self.0, releaseGlobally] }
        }
    }

    impl Board {
        pub(crate) fn new() -> Self {
            Self(NSPasteboard::pasteboardWithUniqueName())
        }

        pub(crate) fn factory(&self, received: mpsc::UnboundedSender<usize>) -> Box<dyn CliprdrServerFactory> {
            Box::new(TestFactory {
                name: self.0.name().to_string(),
                sender: None,
                received,
            })
        }

        pub(crate) fn write(&self, value: &str) {
            self.0.clearContents();
            // SAFETY: This is the immutable AppKit plain-text type.
            let format = unsafe { NSPasteboardTypeString };
            assert!(self.0.setString_forType(&NSString::from_str(value), format));
        }

        pub(crate) fn read(&self) -> String {
            // SAFETY: This is the immutable AppKit plain-text type.
            self.0
                .stringForType(unsafe { NSPasteboardTypeString })
                .unwrap()
                .to_string()
        }
    }

    struct TestFactory {
        name: String,
        sender: Option<mpsc::UnboundedSender<ServerEvent>>,
        received: mpsc::UnboundedSender<usize>,
    }

    impl ServerEventSender for TestFactory {
        fn set_sender(&mut self, sender: mpsc::UnboundedSender<ServerEvent>) {
            self.sender = Some(sender);
        }
    }

    impl CliprdrServerFactory for TestFactory {}

    impl CliprdrBackendFactory for TestFactory {
        fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
            let board = NSPasteboard::pasteboardWithName(&NSString::from_str(&self.name));
            let mut backend = Backend::new(self.sender.clone().unwrap(), &board, || true);
            backend.received = Some(self.received.clone());
            Box::new(backend)
        }
    }

    // oracle: reference a disposable AppKit pasteboard and CF_UNICODETEXT with CRLF and a UTF-16 terminator
    #[tokio::test]
    async fn only_new_text_is_offered_and_disconnect_invalidates_queued_data() {
        let board = Board::new();
        board.write("before");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut backend = Backend::new(tx, &board.0, || true);
        backend.on_ready();
        backend.on_format_data_request(FormatDataRequest { format: TEXT });
        let ServerEvent::ClipboardWithValidity {
            message: ClipboardMessage::SendFormatData(data),
            completion,
            ..
        } = rx.try_recv().unwrap()
        else {
            panic!("missing response")
        };
        assert!(data.is_error());
        completion.send(()).unwrap();
        board.write("A\n\u{1f422}");
        let event = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let ServerEvent::ClipboardWithValidity {
            message: ClipboardMessage::SendInitiateCopy(formats),
            completion,
            ..
        } = event
        else {
            panic!("missing offer")
        };
        assert_eq!(formats, [ClipboardFormat::new(TEXT)]);
        completion.send(()).unwrap();
        backend.on_format_data_request(FormatDataRequest { format: TEXT });
        let ServerEvent::ClipboardWithValidity {
            message: ClipboardMessage::SendFormatData(data),
            is_current,
            ..
        } = rx.try_recv().unwrap()
        else {
            panic!("missing text")
        };
        assert_eq!(data.data(), b"A\0\r\0\n\0\x3d\xd8\x22\xdc\0\0");
        assert!(is_current());
        drop(backend);
        assert!(!is_current());
    }

    // oracle: mutant an old reply overwrites a newer remote offer or a local copy
    #[tokio::test]
    async fn latest_copy_wins_without_echoing_remote_text() {
        let board = Board::new();
        board.write("initial");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut backend = Backend::new(tx, &board.0, || true);
        backend.on_ready();
        let text = [ClipboardFormat::new(TEXT)];
        backend.on_remote_copy(&[ClipboardFormat::new(ClipboardFormatId::CF_DIB)]);
        assert!(rx.try_recv().is_err());
        backend.on_remote_copy(&text);
        backend.on_remote_copy(&text);
        assert_eq!(rx.len(), 1);
        backend.on_format_data_response(FormatDataResponse::new_unicode_string("old"));
        assert_eq!(board.read(), "initial");
        assert_eq!(rx.len(), 2);
        backend.on_format_data_response(FormatDataResponse::new_unicode_string("new\r\n\u{1f422}"));
        assert_eq!(board.read(), "new\n\u{1f422}");
        assert!(backend.channel.poll().is_none());
        backend.on_remote_copy(&text);
        board.write("local");
        backend.on_format_data_response(FormatDataResponse::new_unicode_string("late"));
        assert_eq!(board.read(), "local");
    }

    // oracle: mutant malformed clipboard data clears a valid local copy
    #[tokio::test]
    async fn invalid_text_leaves_the_pasteboard_untouched() {
        let board = Board::new();
        board.write("preserve");
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut backend = Backend::new(tx, &board.0, || true);
        backend.on_ready();
        for data in [
            vec![65, 0],
            vec![65, 0, 0],
            vec![0, 0xd8, 0, 0],
            vec![0, 0, 65, 0, 0, 0],
        ] {
            backend.on_remote_copy(&[ClipboardFormat::new(TEXT)]);
            backend.on_format_data_response(FormatDataResponse::new_data(data));
            assert_eq!(board.read(), "preserve");
        }
    }

    // oracle: mutant a copy just over the text limit tears down the session or blocks the next paste
    #[tokio::test]
    async fn oversized_copy_does_not_block_the_next_paste() {
        use ironrdp_cliprdr::CliprdrServer;
        use ironrdp_cliprdr::pdu::{ClipboardPdu, FormatList};
        use ironrdp_core::encode_vec;
        use ironrdp_pdu::rdp::vc::{ChannelControlFlags, ChannelPduHeader};
        use ironrdp_svc::{StaticChannelSet, StaticVirtualChannel};

        fn receive(channel: &mut StaticVirtualChannel, pdu: ClipboardPdu<'_>) {
            let payload = encode_vec(&pdu).unwrap();
            let mut chunks = payload.chunks(1600).peekable();
            let mut flags = ChannelControlFlags::FLAG_FIRST;
            while let Some(chunk) = chunks.next() {
                if chunks.peek().is_none() {
                    flags |= ChannelControlFlags::FLAG_LAST;
                }
                let mut wire = encode_vec(&ChannelPduHeader {
                    length: u32::try_from(payload.len()).unwrap(),
                    flags,
                })
                .unwrap();
                wire.extend_from_slice(chunk);
                channel.process(&wire).unwrap();
                flags = ChannelControlFlags::empty();
            }
        }

        let board = Board::new();
        board.write("preserve");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut channels = StaticChannelSet::new();
        channels.set_max_message_size(MAX_MESSAGE_SIZE);
        channels.insert(CliprdrServer::new(Box::new(Backend::new(tx, &board.0, || true))));
        let channel = channels.get_by_type_mut::<CliprdrServer>().unwrap();
        channel.start().unwrap();
        for (response, expected) in [
            (FormatDataResponse::new_unicode_string(&"A".repeat(524_288)), "preserve"),
            (FormatDataResponse::new_data(b"B\0\0\0\0\0".as_slice()), "B"),
        ] {
            let offer = FormatList::new_unicode(&[ClipboardFormat::new(TEXT)], true).unwrap();
            receive(channel, ClipboardPdu::FormatList(offer));
            let ServerEvent::ClipboardWithValidity {
                message: ClipboardMessage::SendInitiatePaste(format),
                ..
            } = rx.try_recv().unwrap()
            else {
                panic!("expected text request")
            };
            channel
                .channel_processor_downcast_mut::<CliprdrServer>()
                .unwrap()
                .initiate_paste(format)
                .unwrap();
            receive(channel, ClipboardPdu::FormatDataResponse(response));
            assert_eq!(board.read(), expected);
        }
    }
}
