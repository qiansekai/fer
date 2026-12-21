//! 搜索栏保持原生 Edit、Button 和 CheckBox 的输入与无障碍行为，只改变绘制。

use std::cell::Cell;
use std::rc::Rc;
use winsafe::{self as w, co, gui, prelude::*};

use crate::theme::{self, Fonts, fill, text};
use crate::{App, CHIP_DEFS, HINT, PAD, SEARCH_H, SEARCH_Y, STATUS_H};

const SEARCH_ICON: &str = "\u{e721}";
const CLEAR_ICON: &str = "\u{e711}";
const HISTORY_ICON: &str = "\u{e81c}";
const CHART_ICON: &str = "\u{e9d2}";
const UP_ICON: &str = "\u{e74a}";
const CHECK_ICON: &str = "\u{e73e}";

fn search_rect(hwnd: &w::HWND) -> w::SysResult<w::RECT> {
	let client = hwnd.GetClientRect()?;
	Ok(w::RECT {
		left: gui::dpi_x(PAD),
		top: gui::dpi_y(SEARCH_Y),
		right: client.right - gui::dpi_x(PAD),
		bottom: gui::dpi_y(SEARCH_Y + SEARCH_H),
	})
}

fn rounded(dc: &w::HDC, rect: w::RECT, bg: u32, stroke: u32) -> w::SysResult<()> {
	let brush = w::HBRUSH::GetStockObject(co::STOCK_BRUSH::DC)?;
	let pen = w::HPEN::GetStockObject(co::STOCK_PEN::DC)?;
	let _brush = dc.SelectObject(&brush)?;
	let _pen = dc.SelectObject(&pen)?;
	dc.SetDCBrushColor(theme::color(bg))?;
	dc.SetDCPenColor(theme::color(stroke))?;
	dc.RoundRect(rect, gui::dpi(7, 7).into())
}

fn icon(dc: &w::HDC, fonts: &Fonts, rect: w::RECT, glyph: &str, fg: u32) -> w::SysResult<()> {
	let _font = dc.SelectObject(&*fonts.icons)?;
	text(dc, rect, glyph, fg, co::DT::CENTER | co::DT::NOPREFIX)
}

fn paint_frame(app: &App, dc: &w::HDC) -> w::SysResult<()> {
	let window = app.wnd.hwnd();
	let client = window.GetClientRect()?;
	// WM_SIZE 后先盖住旧的右边线；WS_CLIPCHILDREN 排除了输入框、列表等子控件。
	fill(dc, client, theme::BG)?;
	let frame = search_rect(window)?;
	let focused = w::HWND::GetFocus().is_some_and(|focus| focus == *app.txt_query.hwnd());
	let edge = if focused { theme::ACCENT } else { theme::BORDER };
	rounded(dc, frame, theme::EDIT_BG, edge)?;

	let history = window.ScreenToClientRc(app.btn_history.hwnd().GetWindowRect()?)?;
	let left = history.left - gui::dpi_x(3);
	let inset = gui::dpi_y(8);
	fill(dc, w::RECT {
		left,
		right: left + 1,
		top: frame.top + inset,
		bottom: frame.bottom - inset,
	}, theme::BORDER)?;
	let top = client.bottom - gui::dpi_y(STATUS_H);
	fill(dc, w::RECT { top, bottom: top + 1, ..client }, theme::LINE)?;
	// 分隔同一行里的类型、修改时间和属性筛选。
	for i in 1..app.chips.len() {
		if CHIP_DEFS[i].2 != CHIP_DEFS[i - 1].2 {
			let chip = window.ScreenToClientRc(app.chips[i].hwnd().GetWindowRect()?)?;
			let left = chip.left - gui::dpi_x(8);
			let inset = gui::dpi_y(6);
			fill(dc, w::RECT {
				left,
				right: left + 1,
				top: chip.top + inset,
				bottom: chip.bottom - inset,
			}, theme::LINE)?;
		}
	}
	Ok(())
}

fn bind_edit(app: &App) {
	let edit = &app.txt_query;
	if let Some(label) = &app.search_label {
		label.on().stn_clicked({
			let app = app.clone();
			move || {
				app.focus_query(false);
				Ok(())
			}
		});
		label.on_subclass().wm_paint({
			let label = label.clone();
			let fonts = app.fonts.clone();
			move || {
				let dc = label.hwnd().BeginPaint()?;
				let rect = label.hwnd().GetClientRect()?;
				fill(&dc, rect, theme::EDIT_BG)?;
				icon(&dc, &fonts, rect, SEARCH_ICON, theme::HINT_FG)?;
				Ok(())
			}
		});
	}
	// Edit 可能在焦点切换时自行刷新；默认处理完成后再申请重绘。
	for event in [co::WM::SETFOCUS, co::WM::KILLFOCUS] {
		edit.on_subclass().wm(event, {
			let wnd = app.wnd.clone();
			let edit = edit.clone();
			move |msg| {
				let result = unsafe { edit.hwnd().DefSubclassProc(msg) };
				if let Ok(frame) = search_rect(wnd.hwnd()) {
					let _ = wnd.hwnd().InvalidateRect(Some(&frame), false);
				}
				let _ = edit.hwnd().InvalidateRect(None, false);
				Ok(result)
			}
		});
	}

	// 空框独立画提示；正文、选区和输入法组合始终交给原生 Edit。
	let composing = Rc::new(Cell::new(false));
	for message in [co::WM::IME_STARTCOMPOSITION, co::WM::IME_ENDCOMPOSITION] {
		edit.on_subclass().wm(message, {
			let composing = composing.clone();
			let edit = edit.clone();
			move |p| {
				composing.set(message == co::WM::IME_STARTCOMPOSITION);
				let result = unsafe { edit.hwnd().DefSubclassProc(p) };
				let _ = edit.hwnd().InvalidateRect(None, false);
				Ok(result)
			}
		});
	}
	edit.on_subclass().wm(co::WM::PAINT, {
		let edit = edit.clone();
		let fonts = app.fonts.clone();
		move |p| {
			let hwnd = edit.hwnd();
			// WM_GETTEXTLENGTH 直接报告字符数。空串返回 0，与线程上残留的 LastError 无关。
			if composing.get() || unsafe { hwnd.SendMessage(w::msg::WmGetTextLength {}) } != 0 {
				return Ok(unsafe { hwnd.DefSubclassProc(p) });
			}
			let dc = hwnd.BeginPaint()?;
			let mut rect = hwnd.GetClientRect()?;
			let _font = dc.SelectObject(&*fonts.search)?;
			fill(&dc, rect, theme::EDIT_BG)?;
			rect.left += gui::dpi_x(3);
			text(&dc, rect, HINT, theme::HINT_FG, co::DT::NOPREFIX)?;
			Ok(0)
		}
	});
}

fn draw_button(draw: &w::NMCUSTOMDRAW, fonts: &Fonts, caption: &str, glyph: &str, checked: bool) -> w::SysResult<co::CDRF> {
	if draw.dwDrawStage != co::CDDS::PREPAINT {
		return Ok(co::CDRF::DODEFAULT);
	}
	let dc = &draw.hdc;
	let rc = draw.rc;
	let state = draw.uItemState;
	let base = match glyph {
		HISTORY_ICON | CLEAR_ICON => theme::EDIT_BG,
		_ => theme::BG,
	};
	let bg = if checked || state.has(co::CDIS::SELECTED) {
		theme::ACTIVE
	} else if state.has(co::CDIS::HOT) {
		theme::HOVER
	} else {
		base
	};
	let fg = if checked { theme::ACTIVE_FG } else { theme::FG };
	fill(dc, rc, base)?;
	if bg != base || state.has(co::CDIS::FOCUS) {
		let border = if state.has(co::CDIS::FOCUS) { theme::ACCENT } else { bg };
		rounded(dc, rc, bg, border)?;
	}
	let _font = dc.SelectObject(&*fonts.ui)?;
	let mut label = rc;
	if glyph == CLEAR_ICON {
		icon(dc, fonts, rc, glyph, theme::FG_DIM)?;
	} else if !glyph.is_empty() {
		let cx = dc.GetTextExtentPoint32(caption)?.cx;
		let width = gui::dpi_x(22);
		let left = rc.left + ((rc.right - rc.left - cx - width) / 2).max(0);
		let symbol = w::RECT { left, right: left + gui::dpi_x(17), ..rc };
		icon(dc, fonts, symbol, glyph, if checked { fg } else { theme::HINT_FG })?;
		label.left = left + width;
		text(dc, label, caption, fg, co::DT::LEFT | co::DT::NOPREFIX)?;
	} else {
		text(dc, label, caption, fg, co::DT::CENTER | co::DT::NOPREFIX)?;
	}
	Ok(co::CDRF::SKIPDEFAULT)
}

pub fn bind(app: &App) {
	bind_edit(app);
	app.wnd.on().wm_paint({
		let app = app.clone();
		move || {
			let dc = app.wnd.hwnd().BeginPaint()?;
			paint_frame(&app, &dc)?;
			Ok(())
		}
	});
	app.wnd.on().wm_l_button_down({
		let app = app.clone();
		move |p| {
			let rect = search_rect(app.wnd.hwnd())?;
			if (rect.left..rect.right).contains(&p.coords.x) && (rect.top..rect.bottom).contains(&p.coords.y) {
				app.focus_query(false);
			}
			Ok(())
		}
	});
	for (chip, &(caption, _, _)) in app.chips.iter().zip(&CHIP_DEFS) {
		chip.on().nm_custom_draw({
			let fonts = app.fonts.clone();
			let chip = chip.clone();
			move |draw| {
				let checked = chip.is_checked();
				let glyph = if checked { CHECK_ICON } else { "" };
				Ok(draw_button(draw, &fonts, caption, glyph, checked).unwrap_or(co::CDRF::DODEFAULT))
			}
		});
	}
	for button in [&app.btn_history, &app.btn_du, &app.btn_clear] {
		button.on().nm_custom_draw({
			let fonts = app.fonts.clone();
			let button = button.clone();
			move |draw| {
				let caption = button.hwnd().GetWindowText()?;
				let glyph = match caption.as_str() {
					"清空搜索" => CLEAR_ICON,
					"最近搜索" => HISTORY_ICON,
					"返回上级" => UP_ICON,
					_ => CHART_ICON,
				};
				Ok(draw_button(draw, &fonts, &caption, glyph, false).unwrap_or(co::CDRF::DODEFAULT))
			}
		});
	}
}
