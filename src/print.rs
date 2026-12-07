//! Prints a downloaded attachment through the system: the file type's own
//! "print" verb on Windows (the photo printing dialog for pictures, the PDF
//! reader's for PDFs), and CUPS (`lp`, else `lpr`) on macOS and Linux, which
//! queues the file on the default printer.

use std::path::Path;

/// Whether `content` is something worth handing to a printer: pictures and
/// documents. Stickers, sound and video are not.
pub fn printable(content: &crate::model::Content) -> bool {
    matches!(
        content,
        crate::model::Content::Image { .. } | crate::model::Content::Document { .. }
    )
}

/// Hands `path` to the system to print. It returns once the job is queued or
/// the printing application has started, never after the page comes out.
#[cfg(windows)]
pub fn print_file(path: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    fn wide(text: &std::ffi::OsStr) -> Vec<u16> {
        text.encode_wide().chain(std::iter::once(0)).collect()
    }
    let verb = wide(std::ffi::OsStr::new("print"));
    let file = wide(path.as_os_str());
    // SAFETY: both strings are NUL-terminated and outlive the call; the other
    // pointers are null, which ShellExecuteW accepts.
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    // Values above 32 mean success; below, a SE_ERR_* code.
    match result as isize {
        code if code > 32 => Ok(()),
        // SE_ERR_NOASSOC: no application prints this kind of file.
        31 => Err("no application on this computer prints this kind of file".to_owned()),
        code => Err(format!("Windows refused to print it (code {code})")),
    }
}

/// Hands `path` to the system to print. It returns once the job is queued or
/// the printing application has started, never after the page comes out.
#[cfg(not(windows))]
pub fn print_file(path: &Path) -> Result<(), String> {
    let mut last = String::from("no print system was found (CUPS: lp or lpr)");
    for program in ["lp", "lpr"] {
        match std::process::Command::new(program).arg(path).output() {
            Ok(output) if output.status.success() => return Ok(()),
            Ok(output) => {
                let said = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                last = if said.is_empty() {
                    format!("{program} failed ({})", output.status)
                } else {
                    said
                };
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => last = error.to_string(),
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::printable;
    use crate::model::{Content, Media};

    #[test]
    fn pictures_and_documents_print_and_sound_does_not() {
        let media = Media {
            mime: "image/jpeg".into(),
            size: 1,
            width: None,
            height: None,
            album: None,
            path: None,
            state: Default::default(),
        };
        assert!(printable(&Content::Image {
            caption: None,
            media: media.clone(),
            motion: None,
        }));
        assert!(printable(&Content::Document {
            media: media.clone(),
            file_name: "a.pdf".into(),
            caption: None,
            pages: Some(1),
        }));
        assert!(!printable(&Content::Sticker {
            media,
            animated: false,
        }));
    }
}
