use anyhow::{Result, anyhow, ensure};
use slint::SharedString;
use unicode_segmentation::UnicodeSegmentation;

use crate::{Display, TextRange};

// Slint reports UTF-8 byte offsets, including when a drag runs backwards.
pub fn selected_text(text: SharedString, anchor: i32, cursor: i32) -> SharedString {
    let range = anchor.min(cursor) as usize..anchor.max(cursor) as usize;
    if range == (0..text.len()) {
        return text;
    }
    text.get(range).unwrap_or_default().into()
}

pub fn word_at(text: SharedString, cursor: i32) -> TextRange {
    let offset = cursor as usize;
    let mut previous = None;
    for (start, word) in text.split_word_bound_indices() {
        let end = start + word.len();
        let range = TextRange {
            start: start as i32,
            end: end as i32,
        };
        if offset < end {
            // A tap on the last half of a glyph lands after it, just before a space.
            if start == offset && word.trim().is_empty() {
                return previous.unwrap_or(range);
            }
            return range;
        }
        previous = Some(range);
    }
    previous.unwrap_or_default()
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn write_clipboard(text: String) -> Result<()> {
    // X11/Wayland require a live owner after the write. Keep the handle on the
    // same worker that performs all copies, and release it at worker shutdown.
    thread_local! {
        static CLIPBOARD: std::cell::RefCell<Option<arboard::Clipboard>> = const { std::cell::RefCell::new(None) };
    }
    CLIPBOARD.with_borrow_mut(|slot| {
        let clipboard = match slot {
            Some(clipboard) => clipboard,
            None => slot.insert(arboard::Clipboard::new()?),
        };
        clipboard.set_text(text)?;
        Ok(())
    })
}

pub fn copy(text: String, display: &Display) -> Result<()> {
    ensure!(!text.is_empty(), "Select text to copy.");
    #[cfg(target_os = "android")]
    let result = crate::android::copy_text(&text);
    #[cfg(target_os = "ios")]
    let result = crate::ios::copy_text(&text);
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let result = write_clipboard(text);
    // Platform errors can include the data itself (e.g. a private link).
    result.map_err(|_| anyhow!("Could not copy to the clipboard. Try again."))?;
    display.message("Copied to clipboard.");
    Ok(())
}

pub fn share_url(url: &str) -> Result<()> {
    ensure!(
        url.starts_with("https://"),
        "Only HTTPS links can be shared."
    );
    #[cfg(target_os = "android")]
    let result = crate::android::share_url(url);
    #[cfg(target_os = "ios")]
    let result = crate::ios::share_url(url);
    #[cfg(any(target_os = "android", target_os = "ios"))]
    return result.map_err(|_| anyhow!("Could not open sharing. Try Copy link instead."));
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    anyhow::bail!("Sharing is unavailable. Use Copy link instead.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_forward_backward_and_complete_multiline_unicode() {
        let answer = "One\n世界 [2]\nZoë";
        assert_eq!(selected_text(answer.into(), 4, 10), "世界");
        assert_eq!(selected_text(answer.into(), 10, 4), "世界");
        assert_eq!(selected_text(answer.into(), 0, answer.len() as i32), answer);
        assert!(selected_text(answer.into(), 5, 10).is_empty());
    }

    #[test]
    fn long_press_handles_combining_marks_and_end_of_word() {
        let text = "A cafe\u{301} résumé";
        for cursor in [2, 5, 6, 8] {
            let range = word_at(text.into(), cursor);
            assert_eq!(
                selected_text(text.into(), range.start, range.end),
                "cafe\u{301}"
            );
        }
        let range = word_at(text.into(), text.len() as i32);
        assert_eq!(selected_text(text.into(), range.start, range.end), "résumé");
    }
}
