# macOS RDP Server

This experimental server publishes individual macOS applications over RemoteApp or shares the whole main display with `--desktop`.
The operator chooses one mode at startup.
Clients cannot switch modes or fall back to desktop sharing.

It requires macOS 14.2 or later, runs as the logged-in console user, and serves one client at a time.
The server refuses to run as root and disconnects if Quartz can no longer confirm that the server user owns the active console.
These checks do not detect screen lock.
It uses public macOS APIs only: ScreenCaptureKit for capture, Accessibility for window control, and Quartz events for input.

The listener defaults to `127.0.0.1:3389`.
Set `--bind` to a trusted interface only when clients need network access.
Both modes require a TLS identity and check one configured username and password, not macOS accounts or groups.
The credentials file holds the username and password on its first two lines and must have mode `0600`.
Without `--credentials-file`, set `IRONRDP_MACOS_USERNAME` and `IRONRDP_MACOS_PASSWORD`.

## Sharing the desktop

**Anyone with the configured credentials can see the main display and control the logged-in session, including unrelated applications.**
Do not combine `--desktop` with either publication option.

```sh
ironrdp-macos-server --cert cert.pem --key key.pem --credentials-file credentials --desktop
```

Connect with a standard desktop RDP session, without RemoteApp options.
The server sends bitmap updates in logical display points, including the menu bar and Dock.
Add `--native-pixels` for Retina backing pixels or `--show-cursor` to capture the Mac pointer and ask the client to hide its own.
Both options require `--desktop`.
The server maps pointer input back to logical points and accepts frames up to 8192 pixels on each axis.

Desktop sharing requires all [permissions](#permissions) at startup.
When the resolution changes on the same display, the server renegotiates the size and suspends input until it captures a fresh frame.
Reconnect if the client does not support resizing or if the point mapping changes without a frame size change.
Capture failure, permission loss or a change of main display ends the connection.
Restart the server to share a different display.

## Publishing applications

In RemoteApp mode, each published window reaches the client as a RAIL window ([MS-RDPERP]) presented from its own graphics pipeline surface ([MS-RDPEGFX]).
The server never sends a desktop image in this mode.
Clients must negotiate Enhanced RemoteApp (HIDEF), extended Window List support, and the graphics pipeline.
Once the display starts, the client has 30 seconds to send RAIL client information and complete graphics negotiation.
After desktop synchronization, the server disconnects if the graphics channel closes, a write stalls for five seconds, or the frame limit blocks updates for five seconds.
Clients can suspend frame acknowledgements explicitly without stopping updates or accumulating unwritten frames.

A client can launch only the aliases the server publishes; any other program is refused with `RAIL_EXEC_E_NOT_IN_ALLOWLIST`.

```sh
ironrdp-macos-server --cert cert.pem --key key.pem \
    --credentials-file credentials --publish textedit=com.apple.TextEdit
```

`--publish ALIAS=BUNDLE_ID` may repeat.
`--publish-test-pattern` adds the `test-pattern` alias, a synthetic window drawn by the server that needs no macOS privacy permission and shows the clicks and key presses it receives.
Launch arguments and the working directory must be empty.
The server accepts only the two Execute flags that expand those empty fields.
If a RAIL reply fails or its write stalls for five seconds, the server disconnects without retrying the launch.
Check the windows after reconnecting before launching the application again.

Applications outlive the connection.
Reconnecting to the same server process restores published windows without another launch.
After a server restart, launch the alias again to attach to a running application.
Use the window IDs in the current RAIL snapshot, not macOS window numbers.
Clients can request a published window's bundle identifier to group windows from the same application.
The server sends 16×16 and 32×32 application icons for document windows when available, unless the client suppresses icon orders.
Maximize fits a resizable window to the main display's work area without switching Spaces.
Restore returns it to its previous bounds, even after reconnecting to the same server process.
While you drag or resize, the server tracks window geometry separately from screenshots.
Clients that support scaled graphics show a stretched preview during resizing until the new image is ready.
The preview stops at the nearest edge of the Mac work area, even on a larger client desktop.
On release, the server moves the document window just far enough to fit and shrinks it only if it exceeds the work area.
During interaction, the server uses the latest live frame for the active window and falls back to screenshots when no fresh frame is available.
It continues to process input during capture.
After the initial repaint, it sends changed regions rather than full-width rows when the client can accept them separately.
Activating a document asks macOS to make that specific window the application's main window without promoting floating panels or sheets.
Double-clicks and triple-clicks use the Mac's double-click interval.
When the last published window closes, the server disconnects the client after 20 seconds; it never logs the user out.
Opening another window cancels the countdown, and a new connection starts without one.

## Permissions

Capture needs Screen Recording, window control and pointer hit-testing need Accessibility, and input injection needs event-posting permission.
Grant these permissions to the server app bundle under System Settings > Privacy & Security.
`--check-permissions` prints the current state as JSON.
If ScreenCaptureKit drops a callback, the server discards the incomplete batch and retries once within the original five-second deadline.
In RemoteApp mode, launching a real application without Screen Recording fails with `E_ACCESSDENIED` rather than presenting an empty window.
The server disconnects if ScreenCaptureKit discovery fails, a capture batch times out, or a visible window produces no image for five seconds.

## Keyboard and mouse shortcuts

RemoteApp forwards physical key positions by default.
Use `--windows-shortcuts` to map common editing shortcuts such as Ctrl+C, Ctrl+V and Ctrl+Z to Command and Ctrl+click to Command+click.
Known standalone terminal apps keep Control, but an embedded terminal inherits its host application's shortcuts.
Use `--client-keyboard-layout` to translate printable keys using a matching layout installed on the Mac without switching the Mac's input source.
Unknown layouts and shortcuts keep their physical key positions.

## Clipboard sharing

Clipboard sharing is off by default.
Enable clipboard redirection on the client and choose what to share in either server mode:

- `--clipboard-text` shares plain Unicode text.
- `--clipboard-rich` includes plain text, HTML, RTF and images.
- `--clipboard-files` independently enables on-demand file and folder transfers without redirecting drives.

**The Mac pasteboard belongs to the entire login, including unpublished apps.**
The client can replace its contents on connection and read copies made on the Mac after the clipboard channel starts.
In a VM, Parallels clipboard sharing can extend that access to the host.

Plain text is limited to 1 MiB including the UTF-16 terminator.
Rich clipboard limits each HTML or RTF representation to 4 MiB and each bitmap to 16 MiB.
A file list can contain up to 1,000 entries, including folders.
An incoming static-channel message over 8 MiB ends the session to bound memory use.
With `--clipboard-rich`, this limit rises to 20 MiB.

## Current limits

Only the main display is supported.
RemoteApp always uses logical points.
RemoteApp sends the Mac cursor shape and hotspot separately from window pixels, scaled to fit 32 by 32 pixels.
The client uses its default pointer if it lacks 32-bit pointer support, macOS supplies no shape, or the server cannot confirm the pointer is over a published app.
In RemoteApp mode, an obscured window can still appear in full on the client.
The server drops clicks and scrolling when Accessibility cannot confirm the published process at the pointer.
Move the window clear of the obstruction before retrying.
On disconnect, the server releases held physical keys, Unicode input, and mouse buttons only while it still owns the console.
If the input queue cannot accept a release, the server disconnects the client to trigger that cleanup.
These checks do not isolate the shared desktop: focus and stacking can change between a check and the Quartz event.
RemoteApp does not mirror the macOS menu bar.
In the test VM, Control-F2 focused the menu bar, Right twice selected TextEdit's File menu, and Down opened it as a RemoteApp window.
RDP Unicode input is supported, but input methods have not been validated.
RAIL window actions require a unique Accessibility match in both directions.
When visible documents share the same bounds, the server uses their titles to identify a sheet's owner only if all titles are available and exactly one matches.
The server uses the minimized state to distinguish otherwise identical windows and refuses ambiguous actions.
Audio and drive redirection are not implemented.

## Starting at login

To generate a loopback-only LaunchAgent, put the signed `IronRDPMacServer.app`, `credentials`, `tls/cert.pem` and `tls/key.pem` in one directory owned by the console user.
Set the credentials and private key to mode `0600` and grant the app its [permissions](#permissions) before enabling login startup.
Run the generator as that user on the target Mac:

```sh
python3 server/macos/packaging/launch-agent.py "$HOME/ironrdp-macos-server" \
    --publish textedit=com.apple.TextEdit > com.devolutions.ironrdp.macos-server.plist
plutil -lint com.devolutions.ironrdp.macos-server.plist
```

Repeat `--publish` for other aliases or replace the publications with `--desktop` to share the entire display at login.
The generator prints a plist with absolute paths, not credentials, and installs nothing.
Review it before placing it in `~/Library/LaunchAgents/` for the next graphical login.
Remove the plist to prevent future launches.

## Development VM

[`scripts/parallels-vm.sh`](scripts/parallels-vm.sh) builds the server on the host Mac and runs it in a Parallels macOS guest.
The guest must be running with a console user logged in and Parallels Guest Tools installed.

```sh
server/macos/scripts/parallels-vm.sh run     # build, sign, deploy, and start
server/macos/scripts/parallels-vm.sh status
server/macos/scripts/parallels-vm.sh logs
server/macos/scripts/parallels-vm.sh permissions
server/macos/scripts/parallels-vm.sh stop
```

The default is RemoteApp with TextEdit and the test pattern.
To share the whole VM desktop instead, unset `IRONRDP_PUBLISH` and run `IRONRDP_MODE=desktop server/macos/scripts/parallels-vm.sh run`.
Use `start` instead of `run` to switch modes without rebuilding the deployed binary.
Set `IRONRDP_NATIVE_PIXELS=1` or `IRONRDP_SHOW_CURSOR=1` for the corresponding desktop option.
Set `IRONRDP_WINDOWS_SHORTCUTS=1` or `IRONRDP_CLIENT_KEYBOARD_LAYOUT=1` for the corresponding RemoteApp input options.
Set `IRONRDP_CLIPBOARD_TEXT=1`, `IRONRDP_CLIPBOARD_RICH=1` or `IRONRDP_CLIPBOARD_FILES=1` only if you intend to share the [console pasteboard](#clipboard-sharing).

Files reach the guest over `prlctl exec`, so the guest needs neither shared folders nor SSH.
The script signs each build with a stable local certificate, preserving privacy permissions across redeployments.
Signing keys, the TLS identity, and generated credentials stay under `target/macos-server-dev`.
Starting or stopping the server affects only the managed app bundle's process, not other installations with the same executable name.
Multiple matching processes cause an error rather than being terminated together.

Build and check the package from the repository root on macOS:

```sh
cargo build --locked -p ironrdp-macos-server
cargo test -p ironrdp-macos-server
cargo clippy -p ironrdp-macos-server --all-targets -- -D warnings
cargo fmt --all -- --check
python3 server/macos/scripts/test_parallels_vm.py
```

To check clipboard transfers, reconnects and desktop resizing without changing the VM, run the loopback test from a graphical macOS login with `openssl` on `PATH`:

```sh
cargo build --locked -p ironrdp-agent
cargo test --locked -p ironrdp-macos-server agent_loopback -- --ignored
```

The test uses a private agent socket, temporary TLS identity, disposable pasteboard and synthetic display.
It records pointer events instead of posting them to the Mac.

Connect with `ironrdp-agent` through a dedicated endpoint, pinning the generated certificate by its SHA-256 fingerprint.
The example reads the generated password from the private credentials file:

```sh
export IRONRDP_AGENT_KNOWN_CERTIFICATES="$PWD/target/macos-server-dev/known-certificates"
GUEST_IP=10.211.55.3  # Replace with the guest address printed by `status`.
FINGERPRINT=$(openssl x509 -in target/macos-server-dev/tls-cert.pem -noout -fingerprint -sha256 | cut -d= -f2)
ironrdp-agent daemon start --endpoint macos-vm
ironrdp-agent cert --endpoint macos-vm trust "$GUEST_IP:3389" "$FINGERPRINT"
RDP_PASSWORD=$(sed -n '2p' target/macos-server-dev/credentials)
export RDP_PASSWORD
ironrdp-agent connect --endpoint macos-vm --server "$GUEST_IP:3389" --username ironrdp --no-prompt \
    --prop remoteapplicationmode:i:1 --prop 'remoteapplicationprogram:s:||test-pattern' --prop ironrdp_egfx:i:1
unset RDP_PASSWORD
```

For desktop mode, omit all three `--prop` options.
To generate password-free connection files for the current VM address:

```sh
IRONRDP_ALIAS=textedit server/macos/scripts/parallels-vm.sh profile > target/macos-server-dev/remoteapp.rdp
IRONRDP_MODE=desktop server/macos/scripts/parallels-vm.sh profile > target/macos-server-dev/desktop.rdp
```

Set the same clipboard option when generating the profile as when launching the listener.
The files do not change certificate trust.
With `ironrdp-agent connect --rdp-file`, add `--prop ironrdp_egfx:i:1` for RemoteApp.
On Windows 11, open `remoteapp.rdp` with Remote Desktop Connection (`mstsc.exe`) to launch TextEdit.
The server accepts one client at a time, so disconnect `ironrdp-agent` first.
Both modes work with `ironrdp-agent`.
Desktop mode with `mstsc` and authenticated sessions with Windows App and FreeRDP remain unverified.

To check a running listener, disconnect the dedicated daemon's session after pinning the certificate and run:

```sh
python3 server/macos/scripts/check-vm.py remoteapp --endpoint macos-vm
```

Use `desktop` instead for a desktop listener.
The check verifies server rejection of the opposite mode and two fresh connections.
It leaves the daemon disconnected and uses only the synthetic test window in RemoteApp mode.

[MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp
[MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx
