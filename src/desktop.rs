//! The local X11 display used by default, and its clipboard.
use anyhow::{Context, Result, bail, ensure};
use std::{
    io::{Cursor, Write},
    path::Path,
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};

const X11_SOCKETS: &str = "/tmp/.X11-unix";
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_CLIPBOARD_PIXELS: u64 = 64_000_000;

/// The display for new shells, `computer_use` and pasted images: an explicit
/// `DISPLAY` that is local and usable, otherwise the usable display with the
/// lowest number (normally `:0`).
pub fn default_display() -> Option<String> {
    if let Ok(display) = std::env::var("DISPLAY")
        && display.starts_with(':')
        && usable(&display)
    {
        return Some(display);
    }
    display_numbers(Path::new(X11_SOCKETS))
        .into_iter()
        .map(|number| format!(":{number}"))
        .find(|display| usable(display))
}

/// `DISPLAY` for a new shell, or `None` to leave the inherited value alone,
/// such as an SSH-forwarded display.
pub fn shell_display() -> Option<String> {
    match std::env::var("DISPLAY") {
        Ok(value) if !value.is_empty() && !value.starts_with(':') => None,
        _ => default_display(),
    }
}

fn display_numbers(sockets: &Path) -> Vec<u32> {
    let mut numbers: Vec<u32> = std::fs::read_dir(sockets)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.strip_prefix('X')?.parse().ok())
        .collect();
    numbers.sort_unstable();
    numbers
}

/// Sockets outlive crashed servers and other users' displays refuse us, so
/// only a completed connection counts. A hung server must not block the caller.
#[cfg(target_os = "linux")]
fn usable(display: &str) -> bool {
    let (sender, receiver) = mpsc::channel();
    let display = display.to_owned();
    std::thread::spawn(move || {
        let _ =
            sender.send(x11rb::rust_connection::RustConnection::connect(Some(&display)).is_ok());
    });
    receiver.recv_timeout(PROBE_TIMEOUT).unwrap_or(false)
}

#[cfg(not(target_os = "linux"))]
fn usable(_display: &str) -> bool {
    let _ = (mpsc::channel::<()>, PROBE_TIMEOUT);
    false
}

/// Puts browser clipboard content on the desktop clipboard, where terminal
/// apps such as Claude Code and Codex look for images. Images become PNG, the
/// one format they all accept.
pub fn set_clipboard(content_type: &str, data: &[u8]) -> Result<()> {
    let kind = content_type.split(';').next().unwrap_or("").trim();
    if kind.starts_with("image/") {
        write_clipboard("image/png", &png(data)?)
    } else if kind == "text/plain" {
        std::str::from_utf8(data).context("clipboard text must be UTF-8")?;
        write_clipboard("UTF8_STRING", data)
    } else {
        bail!("the clipboard accepts text or an image")
    }
}

fn png(data: &[u8]) -> Result<Vec<u8>> {
    let reader = image::ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .context("read clipboard image")?;
    let format = reader
        .format()
        .context("unsupported clipboard image format")?;
    let (width, height) = reader.into_dimensions().context("read clipboard image")?;
    ensure!(
        u64::from(width) * u64::from(height) <= MAX_CLIPBOARD_PIXELS,
        "clipboard image is too large"
    );
    if format == image::ImageFormat::Png {
        return Ok(data.to_vec());
    }
    let mut output = Cursor::new(Vec::new());
    image::load_from_memory_with_format(data, format)
        .context("decode clipboard image")?
        .write_to(&mut output, image::ImageFormat::Png)
        .context("encode clipboard image")?;
    Ok(output.into_inner())
}

/// xclip stays in the background to serve the selection until it is replaced.
fn write_clipboard(target: &str, data: &[u8]) -> Result<()> {
    let display =
        default_display().context("no X11 display is available on the server for the clipboard")?;
    let mut child = Command::new("xclip")
        .args(["-selection", "clipboard", "-t", target, "-i"])
        .env("DISPLAY", display)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("install xclip on the server to paste into its clipboard")?;
    let written = child
        .stdin
        .take()
        .context("open xclip input")?
        .write_all(data);
    let status = child.wait().context("wait for xclip")?;
    written.context("send data to xclip")?;
    ensure!(status.success(), "xclip could not set the server clipboard");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn displays_are_ordered_by_number() {
        let temp = tempfile::TempDir::new().unwrap();
        for name in ["X100", "X2", "X10", "Xother", "lock"] {
            std::fs::write(temp.path().join(name), "").unwrap();
        }
        assert_eq!(display_numbers(temp.path()), vec![2, 10, 100]);
        assert!(display_numbers(&temp.path().join("missing")).is_empty());
    }

    #[test]
    fn clipboard_images_become_png_and_other_content_is_rejected() {
        let mut jpeg = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(3, 2)
            .write_to(&mut jpeg, image::ImageFormat::Jpeg)
            .unwrap();
        let converted = png(&jpeg.into_inner()).unwrap();
        assert_eq!(
            image::guess_format(&converted).unwrap(),
            image::ImageFormat::Png
        );
        assert_eq!(png(&converted).unwrap(), converted);
        assert!(png(b"not an image").is_err());
        assert!(set_clipboard("application/zip", b"x").is_err());
        assert!(set_clipboard("text/plain", &[0xff]).is_err());
    }
}
