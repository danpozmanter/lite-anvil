use std::path::Path;
use std::process::{Command, Stdio};

/// Open a web or mail link with the system's default handler. Returns false,
/// opening nothing, for any other target: a document's link to a local
/// program or launcher file would otherwise be run by the handler.
pub fn open_url(url: &str) -> bool {
    if !is_web_url(url) {
        return false;
    }
    launch(url_commands(url));
    true
}

/// Whether `url` names an `http`, `https`, or `mailto` resource.
pub fn is_web_url(url: &str) -> bool {
    url.split_once(':').is_some_and(|(scheme, rest)| {
        let scheme = scheme.to_ascii_lowercase();
        match scheme.as_str() {
            "http" | "https" => rest.starts_with("//") && rest.len() > 2,
            "mailto" => !rest.is_empty(),
            _ => false,
        }
    })
}

/// Show `path` in the system file manager: its containing folder, with the
/// entry itself selected where the file manager supports that.
pub fn reveal_in_file_manager(path: &Path) {
    launch(reveal_commands(path));
}

/// Run `commands` in order on a background thread until one starts and exits
/// successfully. Each child is waited for there, so none outlives its exit
/// unreaped and the UI thread never blocks on a slow launcher.
fn launch(commands: Vec<Command>) {
    let spawned = std::thread::Builder::new()
        .name("desktop-open".into())
        .spawn(move || {
            let count = commands.len();
            for (i, mut cmd) in commands.into_iter().enumerate() {
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                match cmd.status() {
                    Ok(status) if status.success() => return,
                    Ok(_) => {}
                    Err(e) if i + 1 == count => {
                        log::warn!("could not run {:?}: {e}", cmd.get_program());
                    }
                    Err(_) => {}
                }
            }
        });
    if let Err(e) = spawned {
        log::warn!("could not start the desktop-open thread: {e}");
    }
}

#[cfg(target_os = "macos")]
fn url_commands(url: &str) -> Vec<Command> {
    let mut open = Command::new("open");
    open.arg(url);
    vec![open]
}

// rundll32 hands the URL straight to ShellExecute; `cmd /C start` would parse
// `&`, `|`, and `^` inside a link as shell syntax.
#[cfg(windows)]
fn url_commands(url: &str) -> Vec<Command> {
    let mut open = Command::new("rundll32");
    open.args(["url.dll,FileProtocolHandler", url]);
    vec![open]
}

#[cfg(all(unix, not(target_os = "macos")))]
fn url_commands(url: &str) -> Vec<Command> {
    let mut open = Command::new("xdg-open");
    open.arg(url);
    vec![open]
}

#[cfg(target_os = "macos")]
fn reveal_commands(path: &Path) -> Vec<Command> {
    let mut open = Command::new("open");
    open.arg("-R").arg(path);
    vec![open]
}

// Explorer reads `/select,` and the path as one token, so the path is quoted
// by hand; a Windows path cannot contain `"`. Explorer exits non-zero even on
// success, which is why it is the only command tried.
#[cfg(windows)]
fn reveal_commands(path: &Path) -> Vec<Command> {
    use std::os::windows::process::CommandExt;
    let native = path.to_string_lossy().replace('/', "\\");
    let mut explorer = Command::new("explorer");
    explorer.raw_arg(format!("/select,\"{native}\""));
    vec![explorer]
}

// The freedesktop FileManager1 interface selects the entry in Nautilus,
// Dolphin, Nemo, Thunar, and others; without it, open the parent folder.
#[cfg(all(unix, not(target_os = "macos")))]
fn reveal_commands(path: &Path) -> Vec<Command> {
    let mut show_items = Command::new("dbus-send");
    show_items.args([
        "--session",
        "--print-reply",
        "--dest=org.freedesktop.FileManager1",
        "--type=method_call",
        "/org/freedesktop/FileManager1",
        "org.freedesktop.FileManager1.ShowItems",
        &format!("array:string:{}", file_uri(path)),
        "string:",
    ]);
    let mut open_parent = Command::new("xdg-open");
    open_parent.arg(path.parent().unwrap_or(path));
    vec![show_items, open_parent]
}

/// `file://` URI for an absolute path, percent-encoding every byte outside
/// RFC 3986's unreserved set and `/`. A `,` is encoded too, since dbus-send
/// splits array arguments on it.
#[cfg(any(test, all(unix, not(target_os = "macos"))))]
fn file_uri(path: &Path) -> String {
    let text = path.to_string_lossy();
    let mut uri = String::with_capacity(text.len() + 7);
    uri.push_str("file://");
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                uri.push(byte as char)
            }
            _ => uri.push_str(&format!("%{byte:02X}")),
        }
    }
    uri
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_and_mail_links_open() {
        assert!(is_web_url("https://example.com/a?b=1&c=2"));
        assert!(is_web_url("HTTP://example.com"));
        assert!(is_web_url("mailto:someone@example.com"));
        assert!(!is_web_url("file:///usr/bin/xterm"));
        assert!(!is_web_url("evil.desktop"));
        assert!(!is_web_url("C:\\Windows\\System32\\calc.exe"));
        assert!(!is_web_url("javascript:alert(1)"));
        assert!(!is_web_url("https:"));
    }

    #[test]
    fn file_uri_keeps_plain_paths_readable() {
        assert_eq!(
            file_uri(Path::new("/home/me/src/main.rs")),
            "file:///home/me/src/main.rs"
        );
    }

    #[test]
    fn file_uri_percent_encodes_spaces_commas_and_non_ascii() {
        assert_eq!(
            file_uri(Path::new("/tmp/a b,c/é#.txt")),
            "file:///tmp/a%20b%2Cc/%C3%A9%23.txt"
        );
    }
}
