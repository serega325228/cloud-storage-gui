//! OLE targets need not implement IDropTargetHelper. Keep our own drag
//! image above the target, without taking focus or capturing input.
use super::*;
use slint::{Color, Image};
use windows::Win32::{Graphics::Gdi::*, UI::WindowsAndMessaging::*};
use windows_core::w;

pub(super) struct Preview {
    window: HWND,
    offset: i32,
    arrow: HCURSOR,
    unavailable: HCURSOR,
}

impl Preview {
    pub(super) fn new(icon: &Image, tint: Color, scale: f32, multiple: bool) -> Result<Self> {
        let pixels = icon.to_rgba8_premultiplied().ok_or(E_FAIL)?;
        let side = (32. * scale).round() as i32;
        let step = (side / 5).max(1);
        let stack = if multiple { step } else { 0 };
        let edge = side + stack;
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: edge,
                biHeight: -edge,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let arrow = LoadCursorW(None, IDC_ARROW)?;
            let unavailable = LoadCursorW(None, IDC_NO)?;
            let window = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("STATIC"),
                None,
                WS_POPUP,
                0,
                0,
                edge,
                edge,
                None,
                None,
                None,
                None,
            )?;
            let preview = Self {
                window,
                offset: side / 2,
                arrow,
                unavailable,
            };
            let mut bits = std::ptr::null_mut();
            let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
            // Top-down, 32-bit DIB: rows have no padding. Use the same alpha
            // mask and color as FileGlyph, in premultiplied BGRA for Windows.
            let dst =
                std::slice::from_raw_parts_mut(bits.cast::<[u8; 4]>(), (edge * edge) as usize);
            dst.fill([0; 4]);
            let width = pixels.width() as usize;
            let height = pixels.height() as usize;
            for layer in (0..=usize::from(multiple)).rev() {
                let offset = layer * step as usize;
                for y in 0..side as usize {
                    let row = (y * height / side as usize) * width;
                    for x in 0..side as usize {
                        let mask = pixels.as_slice()[row + x * width / side as usize].a;
                        if mask != 0 {
                            let a = if layer == 0 { mask } else { mask / 2 };
                            let channel = |c: u8| (u16::from(c) * u16::from(a) / 255) as u8;
                            dst[(y + offset) * edge as usize + x + offset] = [
                                channel(tint.blue()),
                                channel(tint.green()),
                                channel(tint.red()),
                                a,
                            ];
                        }
                    }
                }
            }
            let dc = CreateCompatibleDC(None);
            let old = SelectObject(dc, bitmap.into());
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
                BlendFlags: 0,
            };
            let result = UpdateLayeredWindow(
                window,
                None,
                None,
                Some(&SIZE { cx: edge, cy: edge }),
                Some(dc),
                Some(&POINT::default()),
                COLORREF::default(),
                Some(&blend),
                ULW_ALPHA,
            );
            let _ = SelectObject(dc, old);
            let _ = DeleteDC(dc);
            let _ = DeleteObject(bitmap.into());
            result?;
            Ok(preview)
        }
    }

    pub(super) fn follow(&self) {
        let mut point = POINT::default();
        unsafe {
            if GetCursorPos(&mut point).is_ok() {
                let _ = SetWindowPos(
                    self.window,
                    Some(HWND_TOPMOST),
                    point.x + self.offset,
                    point.y + self.offset,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
        }
    }

    pub(super) fn set_cursor(&self, copy_allowed: bool) {
        unsafe {
            SetCursor(Some(if copy_allowed {
                self.arrow
            } else {
                self.unavailable
            }));
        }
    }

    pub(super) fn hide(&self) {
        unsafe {
            let _ = ShowWindow(self.window, SW_HIDE);
        }
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.window);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_is_visible_without_an_explorer_target_and_closes_on_release() -> Result<()> {
        for (svg, multiple) in [
            (
                include_bytes!("../../ui/icons/file-text.svg").as_slice(),
                false,
            ),
            (include_bytes!("../../ui/folder.svg").as_slice(), true),
        ] {
            let icon = Image::load_from_svg_data(svg).unwrap();
            let preview = Preview::new(&icon, Color::from_rgb_u8(46, 93, 221), 1., multiple)?;
            let window = preview.window;
            preview.follow();
            unsafe {
                assert!(IsWindowVisible(window).as_bool());
                let mut rect = RECT::default();
                GetWindowRect(window, &mut rect)?;
                assert_eq!(rect.right - rect.left, if multiple { 38 } else { 32 });
                let style = GetWindowLongW(window, GWL_EXSTYLE) as u32;
                assert_ne!(style & WS_EX_TRANSPARENT.0, 0);
                assert_ne!(style & WS_EX_NOACTIVATE.0, 0);
                preview.hide();
                assert!(!IsWindowVisible(window).as_bool());
                drop(preview);
                assert!(!IsWindow(Some(window)).as_bool());
            }
        }
        Ok(())
    }
}
