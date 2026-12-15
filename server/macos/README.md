# macOS RemoteApp Server

Experimental RDP server that publishes individual macOS applications as RemoteApp windows.

It requires macOS 14.2 or later, runs as the logged-in console user, and serves one client at a time.
The server refuses to run as root and disconnects if Quartz can no longer confirm that the server user owns the active console.
These checks do not detect screen lock.
Each published window reaches the client as a RAIL window ([MS-RDPERP]) presented from its own graphics pipeline surface ([MS-RDPEGFX]); the server never sends a desktop image.
Clients must negotiate Enhanced RemoteApp (HIDEF), extended Window List support, and the graphics pipeline.
Once the display starts, the client has 30 seconds to send RAIL client information and complete graphics negotiation.
After desktop synchronization, the server disconnects if the graphics channel closes, a write stalls for five seconds, or the frame limit blocks updates for five seconds.
Clients can suspend frame acknowledgements explicitly without stopping updates or accumulating unwritten frames.
It uses public macOS APIs only: ScreenCaptureKit for window pixels, Accessibility for window control, and Quartz events for input.

## Publishing applications

A client can launch only the aliases the server publishes; any other program is refused with `RAIL_EXEC_E_NOT_IN_ALLOWLIST`.

```sh
ironrdp-macos-server --cert cert.pem --key key.pem \
    --credentials-file credentials --publish textedit=com.apple.TextEdit
```

The listener defaults to `127.0.0.1:3389`.
Set `--bind` to a trusted interface only when clients need network access.

`--publish ALIAS=BUNDLE_ID` may repeat.
`--publish-test-pattern` adds the `test-pattern` alias, a synthetic window drawn by the server that needs no macOS privacy permission and shows the clicks and key presses it receives.
The server checks one configured username and password; it does not consult macOS accounts or groups.
The credentials file holds the username and password on its first two lines and must have mode `0600`.
Without `--credentials-file`, set `IRONRDP_MACOS_USERNAME` and `IRONRDP_MACOS_PASSWORD`.
Launch arguments, a working directory, and Execute flags are refused.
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
When the last published window closes, the server disconnects the client after 20 seconds; it never logs the user out.
Opening another window cancels the countdown, and a new connection starts without one.

## Permissions

Capturing real application windows needs Screen Recording, window control and pointer hit-testing need Accessibility, and input injection needs event-posting permission.
Grant these permissions to the server app bundle under System Settings > Privacy & Security.
`--check-permissions` prints the current state as JSON.
Without Screen Recording, launching a real application fails with `E_ACCESSDENIED` rather than presenting an empty window.
The server disconnects if ScreenCaptureKit discovery fails, a capture batch times out, or a visible window produces no image for five seconds.

## Current limits

The server uses the main display and interprets mouse coordinates in display points; Retina scaling and multiple monitors are not supported.
An obscured window can still appear in full on the client.
The server drops clicks and scrolling when Accessibility cannot confirm the published process at the pointer.
Move the window clear of the obstruction before retrying.
On disconnect, the server releases held physical keys, Unicode input, and mouse buttons only while it still owns the console.
If the input queue cannot accept a release, the server disconnects the client to trigger that cleanup.
These checks do not isolate the shared desktop: focus and stacking can change between a check and the Quartz event.
Scancode input maps physical key positions rather than translating through the active keyboard layout.
The macOS menu bar is not mirrored.
In the test VM, Control-F2 focused the menu bar, Right twice selected TextEdit's File menu, and Down opened it as a RemoteApp window.
RDP Unicode input is supported, but input methods and keyboard-layout compatibility have not been validated.
RAIL window actions require a unique Accessibility match in both directions.
When visible documents share the same bounds, the server uses their titles to identify a sheet's owner only if all titles are available and exactly one matches.
The server uses the minimized state to distinguish otherwise identical windows and refuses ambiguous actions.
Clipboard redirection, cursor shapes, audio, and drive redirection are not implemented.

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

Only `ironrdp-agent` with RemoteApp and EGFX enabled has been exercised; Windows App, `mstsc`, and FreeRDP remain unvalidated.

[MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp
[MS-RDPEGFX]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx
