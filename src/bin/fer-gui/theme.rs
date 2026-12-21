//! 原生控件的字体和深色配色。列表、菜单和输入框均保留系统的键盘与无障碍行为。

use std::ffi::c_void;

use winsafe::{self as w, co, gui, prelude::*};
use w::guard::DeleteObjectGuard;

use crate::{App, menu, toolbar};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

// 设计值按 RGB 书写，统一在这里转换为 Win32 COLORREF。
const fn rgb(hex: u32) -> u32 {
	(hex & 0xff) << 16 | (hex & 0xff00) | (hex >> 16 & 0xff)
}

pub const BG: u32 = rgb(0x23262b);
pub const LIST_BG: u32 = rgb(0x1a1d21);
pub const EDIT_BG: u32 = rgb(0x31363d);
pub const HINT_FG: u32 = rgb(0xb7c1cc);
pub const ACTIVE: u32 = rgb(0x234360);
const SELECTED: u32 = rgb(0x215783);
const INACTIVE: u32 = rgb(0x354353);
pub const ACTIVE_FG: u32 = rgb(0xbbe1ff);
pub const BORDER: u32 = rgb(0x535b66);
pub const FG: u32 = rgb(0xf2f4f7);
pub const FG_DIM: u32 = rgb(0xc0c8d2);
const HEADER_BG: u32 = rgb(0x292d33);
pub const HOVER: u32 = rgb(0x353c45);
pub const LINE: u32 = rgb(0x424952);
pub const ACCENT: u32 = rgb(0x86c9ff);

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

/// 标题栏使用系统暗色外观。
fn apply_window(hwnd: *mut c_void) {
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
fn apply_control(hwnd: *mut c_void, theme_name: &str) {
	unsafe {
		if theme_name.starts_with("DarkMode_") && let Some(proc) = uxtheme_proc(ORD_ALLOW_DARK_MODE_FOR_WINDOW) {
			let allow: unsafe extern "system" fn(*mut c_void, i32) -> i32 =
				std::mem::transmute(proc);
			allow(hwnd, 1);
		}
		let theme = w::WString::from_str(theme_name);
		SetWindowTheme(hwnd, theme.as_ptr(), std::ptr::null());
	}
}

pub struct Fonts {
	pub ui: DeleteObjectGuard<w::HFONT>,
	pub search: DeleteObjectGuard<w::HFONT>,
	pub icons: DeleteObjectGuard<w::HFONT>,
}

impl Fonts {
	pub fn new() -> w::SysResult<Self> {
		let create = |height, family| {
			let mut font = w::LOGFONT::new_face(-gui::dpi_y(height), family);
			font.lfQuality = co::QUALITY::CLEARTYPE;
			font.lfCharSet = co::CHARSET::DEFAULT;
			w::HFONT::CreateFontIndirect(&font)
		};
		Ok(Self {
			ui: create(14, "Segoe UI")?,
			search: create(16, "Segoe UI")?,
			icons: create(15, "Segoe MDL2 Assets")?,
		})
	}
}

fn control_colors(dc: &w::HDC, fg: u32, bg: u32) -> w::AnyResult<w::HBRUSH> {
	dc.SetTextColor(color(fg))?;
	dc.SetBkColor(color(bg))?;
	dc.SetDCBrushColor(color(bg))?;
	Ok(w::HBRUSH::GetStockObject(co::STOCK_BRUSH::DC)?)
}

pub fn bind_dark(app: &App) {
	app.wnd.on().wm_ctl_color_btn(|p| control_colors(&p.hdc, FG, BG));
	app.wnd.on().wm_ctl_color_edit(|p| control_colors(&p.hdc, FG, EDIT_BG));
	app.wnd.on().wm_ctl_color_static(|p| control_colors(&p.hdc, FG_DIM, BG));
	menu::bind_bar(&app.wnd, &app.fonts);
	toolbar::bind(app);
	style_list(&app.list);
}

pub fn apply_controls(app: &App, dark: bool) -> w::SysResult<()> {
	let list = app.list.hwnd();
	let set_font = |hwnd: &w::HWND, font: &w::HFONT| unsafe {
		// 字体由 App 持有直到消息循环结束。
		hwnd.SendMessage(w::msg::WmSetFont { hfont: font.raw_copy(), redraw: false });
	};
	if !dark {
		apply_control(list.ptr(), "Explorer");
		return Ok(());
	}
	apply_window(app.wnd.hwnd().ptr());
	apply_control(list.ptr(), "DarkMode_Explorer");
	set_font(list, &app.fonts.ui);
	if let Some(header) = app.list.header() {
		apply_control(header.hwnd().ptr(), "DarkMode_ItemsView");
		set_font(header.hwnd(), &app.fonts.ui);
	}
	for control in [app.txt_query.hwnd(), app.btn_history.hwnd(), app.btn_du.hwnd(), app.btn_clear.hwnd()] {
		apply_control(control.ptr(), "DarkMode_Explorer");
	}
	set_font(app.txt_query.hwnd(), &app.fonts.search);
	for chip in &app.chips {
		apply_control(chip.hwnd().ptr(), "DarkMode_Explorer");
	}
	unsafe {
		if let Some(tip) = list.SendMessage(w::msg::LvmGetTooltips {}) {
			apply_control(tip.ptr(), "DarkMode_Explorer");
		}
		list.SendMessage(w::msg::LvmSetBkColor { color: Some(color(LIST_BG)) })?;
		list.SendMessage(w::msg::LvmSetTextColor { color: Some(color(FG)) })?;
		list.SendMessage(w::msg::LvmSetTextBkColor { color: Some(color(LIST_BG)) })?;
	}
	Ok(())
}

pub fn color(value: u32) -> w::COLORREF {
	// SAFETY: 所有颜色均由 rgb 生成，不含调色板标志。
	unsafe { w::COLORREF::from_raw(value) }
}

pub fn fill(dc: &w::HDC, rect: w::RECT, background: u32) -> w::SysResult<()> {
	let brush = w::HBRUSH::GetStockObject(co::STOCK_BRUSH::DC)?;
	dc.SetDCBrushColor(color(background))?;
	dc.FillRect(rect, &brush)
}

pub fn text(dc: &w::HDC, mut rect: w::RECT, caption: &str, fg: u32, flags: co::DT) -> w::SysResult<()> {
	if rect.right <= rect.left || rect.bottom <= rect.top || caption.is_empty() {
		return Ok(());
	}
	dc.SetTextColor(color(fg))?;
	dc.SetBkMode(co::BKMODE::TRANSPARENT)?;
	dc.DrawText(caption, &mut rect, co::DT::SINGLELINE | co::DT::VCENTER | co::DT::END_ELLIPSIS | flags)?;
	Ok(())
}

/// 表头与单元格共用列格式。占用视图的后三列都是数值。
pub fn align_numbers(list: &gui::ListView<()>, usage: bool) {
	for index in 2..=4 {
		let mut column = w::LVCOLUMN::default();
		column.mask = co::LVCF::FMT;
		column.fmt = if usage || index == 2 { co::LVCFMT_C::RIGHT } else { co::LVCFMT_C::LEFT };
		let _ = unsafe { list.hwnd().SendMessage(w::msg::LvmSetColumn { index, lvcolumn: &column }) };
	}
}

/// 嵌入的 SysHeader32 把 WM_NOTIFY 发给直接父窗口 SysListView32。
/// 只接管绘制。命中测试、拖动分隔线、滚动和无障碍信息继续由表头维护。
fn style_list(list: &gui::ListView<()>) {
	list.on_subclass().wm(co::WM::NOTIFY, {
		let list = list.clone();
		move |msg| {
			if msg.lparam != 0 && let Some(header) = list.header() {
				// SAFETY: WM_NOTIFY 的 lParam 指向 NMHDR，核对来源和通知码后再读取绘制参数。
				let notify = unsafe { w::msg::WmNotify::from_generic_wm(msg) };
				if notify.nmhdr.hwndFrom == *header.hwnd()
					&& notify.nmhdr.code == co::NM::CUSTOMDRAW.into()
				{
					let draw = unsafe { notify.cast_nmhdr::<w::NMCUSTOMDRAW>() };
					let result = draw_header(header, draw).unwrap_or(co::CDRF::DODEFAULT);
					return Ok(result.raw() as isize);
				}
			}
			Ok(unsafe { list.hwnd().DefSubclassProc(msg) })
		}
	});
	list.on().nm_custom_draw({
		let list = list.clone();
		move |p| {
			let stage = p.mcd.dwDrawStage;
			if stage == co::CDDS::PREPAINT {
				return Ok(co::CDRF::NOTIFYITEMDRAW);
			}
			if stage == co::CDDS::ITEMPREPAINT {
				let index = p.mcd.dwItemSpec as u32;
				// 绘制状态还包含主题的高亮信息，选择以原生列表实际的 LVIS_SELECTED 为准。
				if list.items().get(index).is_selected() {
					let focused = w::HWND::GetFocus().is_some_and(|h| h == *list.hwnd());
					p.mcd.uItemState &= !co::CDIS::SELECTED;
					p.clrTextBk = color(if focused { SELECTED } else { INACTIVE });
					p.clrText = color(FG);
					return Ok(co::CDRF::NEWFONT);
				}
				p.clrTextBk = color(LIST_BG);
				return Ok(co::CDRF::NOTIFYSUBITEMDRAW);
			}
			if stage == (co::CDDS::ITEMPREPAINT | co::CDDS::SUBITEM) {
				p.clrText = color(if p.iSubItem == 0 { FG } else { FG_DIM });
			}
			Ok(co::CDRF::DODEFAULT)
		}
	});
}

fn draw_header(header: &gui::Header, draw: &w::NMCUSTOMDRAW) -> w::SysResult<co::CDRF> {
	let dc = &draw.hdc;
	let rc = draw.rc;
	if draw.dwDrawStage == co::CDDS::PREPAINT {
		fill(dc, rc, HEADER_BG)?;
		return Ok(co::CDRF::NOTIFYITEMDRAW);
	}
	if draw.dwDrawStage != co::CDDS::ITEMPREPAINT {
		return Ok(co::CDRF::DODEFAULT);
	}
	let item = header.items().get(draw.dwItemSpec as u32);
	let format = item.format();
	let hot = draw.uItemState.has(co::CDIS::HOT) || draw.uItemState.has(co::CDIS::SELECTED);
	fill(dc, rc, if hot { HOVER } else { HEADER_BG })?;
	let inset = gui::dpi_y(5);
	fill(dc, w::RECT {
		left: rc.right - 1,
		top: rc.top + inset,
		bottom: rc.bottom - inset,
		..rc
	}, LINE)?;
	let mut content = rc;
	content.left += gui::dpi_x(if draw.dwItemSpec == 0 { 10 } else { 6 });
	content.right -= gui::dpi_x(7);
	let mut caption = item.text();
	let ascending = format.has(co::HDF::SORTUP);
	let sorted = ascending || format.has(co::HDF::SORTDOWN);
	if sorted {
		caption.push_str(if ascending { "  ↑" } else { "  ↓" });
	}
	let align = if format.has(co::HDF::RIGHT) { co::DT::RIGHT } else { co::DT::LEFT };
	text(dc, content, &caption, if sorted { ACCENT } else { FG }, align | co::DT::NOPREFIX)?;
	Ok(co::CDRF::SKIPDEFAULT)
}
