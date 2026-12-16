//! Command-line and environment configuration.

use core::net::SocketAddr;
use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context as _, bail};

pub(crate) const USERNAME_ENV: &str = "IRONRDP_MACOS_USERNAME";
pub(crate) const PASSWORD_ENV: &str = "IRONRDP_MACOS_PASSWORD";
pub(crate) const TEST_PATTERN_ALIAS: &str = "test-pattern";

pub(crate) const HELP: &str = "\
USAGE:
  ironrdp-macos-server --cert <PEM> --key <PEM> [--bind <ADDR>] [--credentials-file <PATH>]
                       [--clipboard-text] [--clipboard-rich] [--clipboard-files]
                       (--desktop [--native-pixels] [--show-cursor] |
                        [--publish <ALIAS>=<BUNDLE ID>]... [--publish-test-pattern] [--windows-shortcuts] [--client-keyboard-layout])
  ironrdp-macos-server --check-permissions

Publish at least one alias or use --desktop to share and control the entire main display.
Use --native-pixels for backing pixels instead of points and --show-cursor to capture the Mac pointer.
For RemoteApp, --windows-shortcuts maps common Ctrl shortcuts and Ctrl+click to Command outside known terminals.
--client-keyboard-layout translates typing with an installed Mac layout matching the RemoteApp client's layout.
Clipboard sharing covers the entire logged-in session, including unpublished apps.
--clipboard-text shares plain text.
--clipboard-rich shares text, HTML, RTF and images.
--clipboard-files independently enables on-demand file and folder transfers.
Without --credentials-file, credentials come from the IRONRDP_MACOS_USERNAME and IRONRDP_MACOS_PASSWORD environment
variables. A credentials file holds the username and password on its first two lines and must be private to its owner.
The listener defaults to 127.0.0.1:3389.
";

/// What a published alias launches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Publication {
    Bundle(String),
    TestPattern,
}

pub(crate) enum Action {
    Help,
    CheckPermissions,
    Serve(Config),
}

#[derive(Clone, Copy)]
pub(crate) struct DesktopOptions {
    pub(crate) native_pixels: bool,
    pub(crate) show_cursor: bool,
}

pub(crate) struct Config {
    pub(crate) bind: SocketAddr,
    pub(crate) cert: PathBuf,
    pub(crate) key: PathBuf,
    pub(crate) username: String,
    pub(crate) password: String,
    pub(crate) desktop: Option<DesktopOptions>,
    pub(crate) windows_shortcuts: bool,
    pub(crate) client_keyboard_layout: bool,
    pub(crate) clipboard_text: bool,
    pub(crate) clipboard_rich: bool,
    pub(crate) clipboard_files: bool,
    /// Keyed by lowercase alias.
    pub(crate) publications: BTreeMap<String, Publication>,
}

pub(crate) fn parse() -> anyhow::Result<Action> {
    parse_args(pico_args::Arguments::from_env())
}

fn parse_args(mut args: pico_args::Arguments) -> anyhow::Result<Action> {
    if args.contains(["-h", "--help"]) {
        return Ok(Action::Help);
    }
    if args.contains("--check-permissions") {
        return Ok(Action::CheckPermissions);
    }

    let bind = args
        .opt_value_from_str("--bind")?
        .unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 3389)));
    let cert: PathBuf = args.value_from_str("--cert").context("--cert is required")?;
    let key: PathBuf = args.value_from_str("--key").context("--key is required")?;

    let desktop = args.contains("--desktop");
    let windows_shortcuts = args.contains("--windows-shortcuts");
    let client_keyboard_layout = args.contains("--client-keyboard-layout");
    if desktop && (windows_shortcuts || client_keyboard_layout) {
        bail!("--windows-shortcuts and --client-keyboard-layout cannot be used with --desktop");
    }
    let clipboard_text = args.contains("--clipboard-text");
    let clipboard_rich = args.contains("--clipboard-rich");
    let clipboard_files = args.contains("--clipboard-files");
    let options = DesktopOptions {
        native_pixels: args.contains("--native-pixels"),
        show_cursor: args.contains("--show-cursor"),
    };
    if !desktop && (options.native_pixels || options.show_cursor) {
        bail!("--native-pixels and --show-cursor require --desktop");
    }
    let mut publications = BTreeMap::new();
    if args.contains("--publish-test-pattern") {
        publications.insert(TEST_PATTERN_ALIAS.to_owned(), Publication::TestPattern);
    }
    for value in args.values_from_str::<_, String>("--publish")? {
        let Some((alias, bundle_id)) = value.split_once('=') else {
            bail!("--publish expects ALIAS=BUNDLE_ID, got `{value}`");
        };
        let alias = alias.trim().to_ascii_lowercase();
        if alias.is_empty() || bundle_id.trim().is_empty() {
            bail!("--publish expects a non-empty alias and bundle identifier");
        }
        if publications
            .insert(alias.clone(), Publication::Bundle(bundle_id.trim().to_owned()))
            .is_some()
        {
            bail!("alias `{alias}` is published twice");
        }
    }
    if desktop && !publications.is_empty() {
        bail!("--desktop cannot be combined with application publications");
    }
    if !desktop && publications.is_empty() {
        bail!("publish at least one application or specify --desktop");
    }

    let (username, password) = match args.opt_value_from_str::<_, PathBuf>("--credentials-file")? {
        Some(path) => read_credentials(&path)?,
        None => (
            std::env::var(USERNAME_ENV).with_context(|| format!("{USERNAME_ENV} is not set"))?,
            std::env::var(PASSWORD_ENV).with_context(|| format!("{PASSWORD_ENV} is not set"))?,
        ),
    };
    if username.is_empty() || password.is_empty() {
        bail!("the username and password must be non-empty");
    }

    let remaining = args.finish();
    if !remaining.is_empty() {
        bail!("unexpected arguments: {remaining:?}");
    }

    Ok(Action::Serve(Config {
        bind,
        cert,
        key,
        username,
        password,
        desktop: desktop.then_some(options),
        windows_shortcuts,
        client_keyboard_layout,
        clipboard_text,
        clipboard_rich,
        clipboard_files,
        publications,
    }))
}

/// Reads a username and password from the first two lines of a file only its owner can read.
fn read_credentials(path: &std::path::Path) -> anyhow::Result<(String, String)> {
    use std::os::unix::fs::MetadataExt as _;

    let metadata = std::fs::metadata(path).with_context(|| format!("read {}", path.display()))?;
    if metadata.mode() & 0o077 != 0 {
        bail!("{} must not be readable by group or others", path.display());
    }
    let contents = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let mut lines = contents.lines();
    let username = lines.next().unwrap_or_default().to_owned();
    let password = lines.next().unwrap_or_default().to_owned();
    Ok((username, password))
}

#[cfg(test)]
mod tests {
    use super::*;

    // oracle: mutant the RemoteApp input options default on or enable each other
    #[test]
    fn remote_app_keyboard_options_are_independent_opt_ins() {
        use std::io::Write as _;

        let mut credentials = tempfile::NamedTempFile::new_in(".").unwrap();
        writeln!(credentials, "user\npassword").unwrap();
        let options = |flags: &[&str]| {
            let args = [
                "--cert",
                "cert.pem",
                "--key",
                "key.pem",
                "--credentials-file",
                credentials.path().to_str().unwrap(),
                "--publish",
                "editor=com.apple.TextEdit",
            ]
            .into_iter()
            .chain(flags.iter().copied())
            .map(Into::into)
            .collect();
            let Action::Serve(config) = parse_args(pico_args::Arguments::from_vec(args)).unwrap() else {
                panic!("expected a RemoteApp server");
            };
            (config.windows_shortcuts, config.client_keyboard_layout)
        };
        assert_eq!(options(&[]), (false, false));
        assert_eq!(options(&["--windows-shortcuts"]), (true, false));
        assert_eq!(options(&["--client-keyboard-layout"]), (false, true));
    }

    // oracle: mutant an empty publication list or a mixed command silently shares the desktop
    #[test]
    fn desktop_requires_explicit_exclusive_selection() {
        let reject = |options: &[&str]| {
            let args = ["--cert", "cert.pem", "--key", "key.pem"]
                .into_iter()
                .chain(options.iter().copied())
                .map(Into::into)
                .collect();
            let Err(error) = parse_args(pico_args::Arguments::from_vec(args)) else {
                panic!("accepted ambiguous selection: {options:?}");
            };
            assert!(error.to_string().contains("--desktop"), "{options:?}: {error}");
        };
        reject(&[]);
        reject(&["--desktop", "--publish-test-pattern"]);
        reject(&["--desktop", "--windows-shortcuts"]);
        reject(&["--desktop", "--client-keyboard-layout"]);
        reject(&["--publish", "editor=com.apple.TextEdit", "--desktop"]);
        reject(&["--publish-test-pattern", "--native-pixels"]);
        reject(&["--publish-test-pattern", "--show-cursor"]);
    }
}
