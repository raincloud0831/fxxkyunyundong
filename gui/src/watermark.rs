#![cfg(target_os = "windows")]

use std::f64::consts::PI;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::Once;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    ClientToScreen, CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject,
    GdiFlush, GetDC, GetTextExtentPoint32W, ReleaseDC, SelectObject, SetBkMode, SetGraphicsMode,
    SetTextColor, SetWorldTransform, TextOutW, AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, GM_ADVANCED, HGDIOBJ,
    TRANSPARENT, XFORM,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, IsIconic,
    IsWindowVisible, HWND_TOP, MA_NOACTIVATE, RegisterClassExW, SetWindowPos, ShowWindow,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, UpdateLayeredWindow, HTTRANSPARENT, SW_HIDE,
    SW_SHOWNOACTIVATE, ULW_ALPHA, WM_MOUSEACTIVATE, WM_NCHITTEST, WNDCLASSEXW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe extern "system" fn overlay_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // 水印层必须完全穿透鼠标：命中测试直接返回 HTTRANSPARENT，且不允许被鼠标激活。
    if msg == WM_NCHITTEST {
        return HTTRANSPARENT as LRESULT;
    }
    if msg == WM_MOUSEACTIVATE {
        return MA_NOACTIVATE as LRESULT;
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

static CLASS_ONCE: Once = Once::new();
static mut CLASS_REGISTERED: bool = false;

fn ensure_class(hinstance: windows_sys::Win32::Foundation::HINSTANCE) -> bool {
    unsafe {
        CLASS_ONCE.call_once(|| {
            let class_name = wide("FxxkYunYundongNativeWatermark");
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(overlay_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: null_mut(),
                hCursor: null_mut(),
                hbrBackground: null_mut(),
                lpszMenuName: null(),
                lpszClassName: class_name.as_ptr(),
                hIconSm: null_mut(),
            };
            // class_name 仅是注册时读取，系统会自行复制类名。
            CLASS_REGISTERED = RegisterClassExW(&wc) != 0;
        });
        CLASS_REGISTERED
    }
}

pub struct WatermarkOverlay {
    hwnd: HWND,
    owner: HWND,
    lines: [String; 3],
    visible: bool,
    dirty: bool,
    last_rect: RECT,
    rendered_size: (i32, i32),
    rendered_dpi: u32,
}

impl WatermarkOverlay {
    pub fn new(owner_raw: isize) -> Option<Self> {
        unsafe {
            let hinstance = GetModuleHandleW(null());
            if !ensure_class(hinstance) {
                return None;
            }
            let owner = owner_raw as HWND;
            let class_name = wide("FxxkYunYundongNativeWatermark");
            let title = wide("fxxkyunyundong-watermark");
            let ex_style = WS_EX_LAYERED
                | WS_EX_TRANSPARENT
                | WS_EX_NOACTIVATE
                | WS_EX_TOOLWINDOW;
            let hwnd = CreateWindowExW(
                ex_style,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                owner,
                null_mut(),
                hinstance,
                null(),
            );
            if hwnd.is_null() {
                return None;
            }
            // 禁用覆盖窗的输入能力，确保所有点击/滚轮都落到下层 WebView2；窗口仍可正常显示与更新。
            let _ = EnableWindow(hwnd, 0);
            Some(Self {
                hwnd,
                owner,
                lines: [
                    "fxxkyunyundong".to_string(),
                    "未登录 · 暂无实名信息".to_string(),
                    "登录后自动显示水印".to_string(),
                ],
                visible: false,
                dirty: true,
                last_rect: RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                },
                rendered_size: (0, 0),
                rendered_dpi: 0,
            })
        }
    }

    pub fn update(&mut self, lines: &[String; 3]) {
        if self.lines != *lines {
            self.lines = lines.clone();
            self.dirty = true;
        }
        unsafe {
            if IsWindowVisible(self.owner) == 0 || IsIconic(self.owner) != 0 {
                if self.visible {
                    ShowWindow(self.hwnd, SW_HIDE);
                    self.visible = false;
                }
                return;
            }
            let mut client = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if GetClientRect(self.owner, &mut client) == 0 {
                return;
            }
            let mut origin = POINT { x: 0, y: 0 };
            if ClientToScreen(self.owner, &mut origin) == 0 {
                return;
            }
            let width = (client.right - client.left).max(1);
            let height = (client.bottom - client.top).max(1);
            let rect = RECT {
                left: origin.x,
                top: origin.y,
                right: origin.x + width,
                bottom: origin.y + height,
            };
            let dpi = GetDpiForWindow(self.owner).max(96);
            let content_changed = self.dirty
                || self.rendered_size != (width, height)
                || self.rendered_dpi != dpi;
            if content_changed {
                if self.render_and_update(rect, width, height, dpi) {
                    self.dirty = false;
                    self.rendered_size = (width, height);
                    self.rendered_dpi = dpi;
                    self.last_rect = rect;
                    if !self.visible {
                        ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                        self.visible = true;
                        // 作为 owner 的 owned window，紧贴在 owner 之上。
                        SetWindowPos(
                            self.hwnd,
                            HWND_TOP,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                        );
                    }
                }
            } else {
                let moved = rect.left != self.last_rect.left
                    || rect.top != self.last_rect.top
                    || rect.right != self.last_rect.right
                    || rect.bottom != self.last_rect.bottom;
                if moved {
                    SetWindowPos(
                        self.hwnd,
                        HWND_TOP,
                        rect.left,
                        rect.top,
                        width,
                        height,
                        SWP_NOACTIVATE,
                    );
                    self.last_rect = rect;
                }
                if !self.visible {
                    ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                    self.visible = true;
                }
            }
        }
    }

    unsafe fn render_and_update(
        &self,
        rect: RECT,
        width: i32,
        height: i32,
        dpi: u32,
    ) -> bool {
        let scale = dpi as f64 / 96.0;
        let memdc = CreateCompatibleDC(null_mut());
        if memdc.is_null() {
            return false;
        }
        let header = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: (width * height * 4) as u32,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };
        let bmi = BITMAPINFO {
            bmiHeader: header,
            bmiColors: [windows_sys::Win32::Graphics::Gdi::RGBQUAD {
                rgbBlue: 0,
                rgbGreen: 0,
                rgbRed: 0,
                rgbReserved: 0,
            }],
        };
        let mut bits: *mut core::ffi::c_void = null_mut();
        let bitmap = CreateDIBSection(memdc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bitmap.is_null() || bits.is_null() {
            if !bitmap.is_null() {
                DeleteObject(bitmap as HGDIOBJ);
            }
            DeleteDC(memdc);
            return false;
        }
        let old_bitmap = SelectObject(memdc, bitmap as HGDIOBJ);
        let pixel_count = (width as usize) * (height as usize);
        let pixels = std::slice::from_raw_parts_mut(bits as *mut u8, pixel_count * 4);
        pixels.fill(0xFF); // 白底；GDI 黑字抗锯齿的灰度作为覆盖率

        let face = wide("Microsoft YaHei UI");
        let main_h = -((16.0 * scale).round().max(8.0) as i32);
        let sub_h = -((15.0 * scale).round().max(8.0) as i32);
        let font_main = CreateFontW(
            main_h, 0, 0, 0, 600, 0, 0, 0, 1, 0, 0, ANTIALIASED_QUALITY as u32, 0, face.as_ptr(),
        );
        let font_sub = CreateFontW(
            sub_h, 0, 0, 0, 500, 0, 0, 0, 1, 0, 0, ANTIALIASED_QUALITY as u32, 0, face.as_ptr(),
        );
        if font_main.is_null() || font_sub.is_null() {
            if !font_main.is_null() {
                DeleteObject(font_main as HGDIOBJ);
            }
            if !font_sub.is_null() {
                DeleteObject(font_sub as HGDIOBJ);
            }
            SelectObject(memdc, old_bitmap);
            DeleteObject(bitmap as HGDIOBJ);
            DeleteDC(memdc);
            return false;
        }

        SetBkMode(memdc, TRANSPARENT as i32);
        SetTextColor(memdc, 0);
        SetGraphicsMode(memdc, GM_ADVANCED);

        let mut widths = [0i32; 3];
        for (idx, font) in [font_main, font_sub, font_sub].iter().enumerate() {
            SelectObject(memdc, *font as HGDIOBJ);
            let text = wide(&self.lines[idx]);
            let mut size = SIZE { cx: 0, cy: 0 };
            GetTextExtentPoint32W(
                memdc,
                text.as_ptr(),
                (text.len().saturating_sub(1)) as i32,
                &mut size,
            );
            widths[idx] = size.cx;
        }
        let block_width = widths[0].max(widths[1]).max(widths[2]).max(1) as f64;
        let lh_main = 25.0 * scale;
        let lh_sub = 23.0 * scale;
        let block_height = lh_main + lh_sub * 2.0 + 6.0 * scale;
        let angle = 24.0f64;
        let rad = angle * PI / 180.0;
        let rotated_w = block_width * rad.cos() + block_height * rad.sin();
        let rotated_h = block_width * rad.sin() + block_height * rad.cos();
        let tile_w = (390.0 * scale).max(rotated_w + 94.0 * scale).max(1.0);
        let tile_h = (230.0 * scale).max(rotated_h + 70.0 * scale).max(1.0);
        let xform = XFORM {
            eM11: rad.cos() as f32,
            eM12: -rad.sin() as f32,
            eM21: rad.sin() as f32,
            eM22: rad.cos() as f32,
            eDx: 0.0,
            eDy: 0.0,
        };
        let mut row = 0i32;
        let mut cy = -tile_h;
        while cy < height as f64 + tile_h {
            let row_offset = if row % 2 == 0 { 0.0 } else { tile_w / 2.0 };
            let mut cx = -tile_w - row_offset;
            while cx < width as f64 + tile_w {
                let center_x = cx + tile_w / 2.0;
                let center_y = cy + tile_h / 2.0;
                let mut xf = xform;
                xf.eDx = center_x as f32;
                xf.eDy = center_y as f32;
                SetWorldTransform(memdc, &xf);
                let mut top = -block_height / 2.0;
                for (idx, font) in [font_main, font_sub, font_sub].iter().enumerate() {
                    SelectObject(memdc, *font as HGDIOBJ);
                    let text = wide(&self.lines[idx]);
                    let x = -widths[idx] as f64 / 2.0;
                    TextOutW(
                        memdc,
                        x.round() as i32,
                        top.round() as i32,
                        text.as_ptr(),
                        (text.len().saturating_sub(1)) as i32,
                    );
                    top += if idx == 0 { lh_main } else { lh_sub };
                }
                cx += tile_w;
            }
            cy += tile_h;
            row += 1;
        }
        GdiFlush();

        // 黑字白底 → 预乘 alpha 的灰蓝水印。颜色与原 Qt 版一致：RGB(128,139,157), alpha=96/255。
        const C_R: u32 = 128;
        const C_G: u32 = 139;
        const C_B: u32 = 157;
        const MAX_ALPHA: u32 = 96;
        for px in pixels.chunks_exact_mut(4) {
            let r = px[2] as u32;
            let coverage = 255u32.saturating_sub(r);
            let alpha = (coverage * MAX_ALPHA + 127) / 255;
            px[0] = ((C_B * alpha + 127) / 255) as u8;
            px[1] = ((C_G * alpha + 127) / 255) as u8;
            px[2] = ((C_R * alpha + 127) / 255) as u8;
            px[3] = alpha as u8;
        }

        let screen_dc = GetDC(null_mut());
        let dst = POINT {
            x: rect.left,
            y: rect.top,
        };
        let size = SIZE {
            cx: width,
            cy: height,
        };
        let src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let ok = UpdateLayeredWindow(
            self.hwnd,
            screen_dc,
            &dst,
            &size,
            memdc,
            &src,
            0,
            &blend,
            ULW_ALPHA,
        ) != 0;
        if !screen_dc.is_null() {
            ReleaseDC(null_mut(), screen_dc);
        }
        SelectObject(memdc, old_bitmap);
        DeleteObject(font_main as HGDIOBJ);
        DeleteObject(font_sub as HGDIOBJ);
        DeleteObject(bitmap as HGDIOBJ);
        DeleteDC(memdc);
        ok
    }
}

impl Drop for WatermarkOverlay {
    fn drop(&mut self) {
        unsafe {
            if !self.hwnd.is_null() {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}
