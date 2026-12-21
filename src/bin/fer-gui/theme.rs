//! 深色模式支持。
//!
//! Windows 没有官方的 Win32 深色 API，业界通行做法是三层叠加，缺任何一层都会「花」：
//!   1. uxtheme 序号导出 `AllowDarkModeForWindow`(133) / `SetPreferredAppMode`(135)
//!   2. `SetWindowTheme` 把控件主题切到 `DarkMode_Explorer` / `DarkMode_ItemsView`
//!   3. `DwmSetWindowAttribute`(20) 让标题栏变深
//!
//! 颜色本身还要靠 `WM_CTLCOLOR*`（返回深色画刷）与 ListView 自绘（NM_CUSTOMDRAW）。
//! 两个序号导出没有符号名，只能 `GetProcAddress` 按序号取；老系统上取不到时静默降级为浅色。

use std::ffi::c_void;

use winsafe::{self as w};
use windows_sys::Win32::Graphics::Gdi::CreateSolidBrush;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

// COLORREF 布局是 0x00BBGGRR（不是 RGB 顺序）。
pub const BG: u32 = 0x002B_2B2B;
pub const HEADER_BG: u32 = 0x0033_363B;
pub const LIST_BG: u32 = 0x0020_2020;
pub const EDIT_BG: u32 = 0x00D8_D8D8;
pub const EDIT_FG: u32 = 0x0020_2020;
pub const SELECT: u32 = 0x0096_5F2A;
pub const FG: u32 = 0x00F4_F4F4;
pub const FG_DIM: u32 = 0x00CC_CCCC;

#[link(name = "uxtheme")]
unsafe extern "system" {
	fn SetWindowTheme(hwnd: *mut c_void, sub_app_name: *const u16, sub_id_list: *const u16) -> i32;
}

#[link(name = "dwmapi")]
unsafe extern "system" {
	fn DwmSetWindowAttribute(
		hwnd: *mut c_void,
		attribute: u32,
		pv_attribute: *const c_void,
		cb_attribute: u32,
	) -> i32;
}

/// `uxtheme!AllowDarkModeForWindow` 序号。
const ORD_ALLOW_DARK_MODE_FOR_WINDOW: usize = 133;
/// `uxtheme!SetPreferredAppMode` 序号。
const ORD_SET_PREFERRED_APP_MODE: usize = 135;
const PREFERRED_MODE_FORCE_DARK: i32 = 2;
/// `DWMWA_USE_IMMERSIVE_DARK_MODE`（Win10 1903+ 为 20）。
const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;

/// 取 uxtheme 的序号导出；取不到返回 None（老系统降级）。
unsafe fn uxtheme_proc(
	ordinal: usize,
) -> Option<unsafe extern "system" fn() -> isize> {
	let module = unsafe { GetModuleHandleW(w::WString::from_str("uxtheme.dll").as_ptr()) };
	if module.is_null() {
		return None;
	}
	unsafe { GetProcAddress(module, ordinal as *const u8) }
}

/// 启动时读取应用配色。系统不支持这些入口时保留标准控件颜色。
pub fn init_dark_mode() -> bool {
	use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
	use windows_sys::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
	use windows_sys::Win32::UI::WindowsAndMessaging::{SPI_GETHIGHCONTRAST, SystemParametersInfoW};
	let key = w::WString::from_str(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
	let name = w::WString::from_str("AppsUseLightTheme");
	let mut light = 1u32;
	let mut size = std::mem::size_of_val(&light) as u32;
	unsafe {
		if RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_REG_DWORD,
			std::ptr::null_mut(), (&raw mut light).cast(), &mut size) != 0 || light != 0 {
			return false;
		}
		let mut contrast = HIGHCONTRASTW::default();
		contrast.cbSize = std::mem::size_of_val(&contrast) as u32;
		if SystemParametersInfoW(SPI_GETHIGHCONTRAST, contrast.cbSize,
			(&raw mut contrast).cast(), 0) == 0 || contrast.dwFlags & HCF_HIGHCONTRASTON != 0 {
			return false;
		}
		let Some(set_mode) = uxtheme_proc(ORD_SET_PREFERRED_APP_MODE) else {
			return false;
		};
		let set_mode: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(set_mode);
		set_mode(PREFERRED_MODE_FORCE_DARK);
		true
	}
}

/// 窗口级：允许深色、切窗口主题、刷深标题栏。
pub fn apply_window(hwnd: *mut c_void) {
	unsafe {
		apply_control(hwnd, "DarkMode_Explorer");
		let on: i32 = 1;
		DwmSetWindowAttribute(
			hwnd,
			DWMWA_USE_IMMERSIVE_DARK_MODE,
			&on as *const i32 as *const c_void,
			std::mem::size_of::<i32>() as u32,
		);
	}
}

/// 控件级：切到指定的深色控件主题（`DarkMode_Explorer` / `DarkMode_ItemsView`）。
pub fn apply_control(hwnd: *mut c_void, theme_name: &str) {
	unsafe {
		if let Some(proc) = uxtheme_proc(ORD_ALLOW_DARK_MODE_FOR_WINDOW) {
			let allow: unsafe extern "system" fn(*mut c_void, i32) -> i32 =
				std::mem::transmute(proc);
			allow(hwnd, 1);
		}
		let theme = w::WString::from_str(theme_name);
		SetWindowTheme(hwnd, theme.as_ptr(), std::ptr::null());
	}
}

/// 创建一个实心画刷（进程退出时由系统回收；窗口类画刷不显式删除是常规做法）。
pub fn solid(color: u32) -> *mut c_void {
	unsafe { CreateSolidBrush(color) }
}
