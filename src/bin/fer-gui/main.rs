#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! fer GUI —— fer（File Express Retriever）的 Windows 原生前端。
//!
//! 纯 Rust + winsafe（手写 Win32 绑定，零 C 依赖、零第三方运行时依赖）；数据面走
//! 常驻 fer serve 的 HTTP API（默认 127.0.0.1:19876）。
//!
//! 线程模型：UI 线程只碰控件；后台线程只做 HTTP；结果经 mpsc 回到 UI 线程，由
//! WM_TIMER 驱动消费（跨线程直接操作控件会死锁，winsafe 文档明确要求走 UI 线程）。

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

use winsafe::{self as w, co, gui, prelude::*};

mod actions;
mod config;
mod ferapi;
mod format;
mod history;
mod http;
mod json;
mod menu;
mod query;
mod serve_ctl;
mod theme;

use config::Config;
use ferapi::{FerClient, Hit, SearchResult};
use query::{SearchState, SortKey, sort_from_column};

const PAD: i32 = 8;
const RESULTS_Y: i32 = 64;
const HEADER_H: i32 = 22;
const STATUS_H: i32 = 26;
const TITLE_BASE: &str = "fer GUI";
const SEARCH_TITLES: [&str; 5] = ["名称", "所在目录", "大小", "修改时间", "类型"];
const TIMER_PUMP: usize = 1;
/// 输入防抖期间的泵间隔。
const TIMER_PUMP_MS: u32 = 20;
/// 空闲心跳间隔：只用来兜底处理迟到的回包，不做事时开销可忽略。
const TIMER_IDLE_MS: u32 = 200;
const TIMER_STATS: usize = 2;
const TIMER_STATS_MS: u32 = 4000;
const DEBOUNCE_MS: u64 = 80;
/// 快捷筛选 chip：(显示文本, 查询 term, 互斥组)。
///
/// 语义是**开关**：点一次加入、再点一次移除；互斥组内加入新值会先剔除同组旧值
/// （文件 vs 目录、今天 vs 本周）。组为 `None` 的 chip 可自由叠加。
const CHIP_DEFS: [(&str, &str, Option<&str>); 6] = [
	("文件", "type:file", Some("type")),
	("目录", "type:dir", Some("type")),
	("今天", "dm:today", Some("dm")),
	("本周", "dm:thisweek", Some("dm")),
	(">1MB", "size:>1mb", None),
	("隐藏", "hidden:true", None),
];
const HTTP_TIMEOUT: Duration = Duration::from_millis(4000);
/// 动态「最近查询」菜单项 ID 基址（ID = 基址 + 历史序号）。
const MENU_HISTORY_BASE: u16 = 1000;
const MENU_HISTORY_CLEAR: u16 = 1999;
/// 加速键专用命令（不属菜单栏，只给窗口消息循环用）。
const CMD_HISTORY_OPEN: u16 = 1998;
const CMD_ENTER_KEY: u16 = 1997;
const CMD_FOCUS_SEARCH: u16 = 1996;

fn main() {
	if let Err(err) = App::create_and_run() {
		w::HWND::NULL
			.MessageBox(&err.to_string(), "fer GUI - uncaught error", co::MB::ICONERROR)
			.unwrap();
	}
}

/// 后台线程 -> UI 线程的消息。
enum TaskMsg {
	Search { generation: u64, result: Result<SearchResult, String> },
	Du { generation: u64, result: Result<ferapi::DuResult, String> },
	ServeUp(serve_ctl::ServeStatus),
	IndexInfo(String),
}

/// 面包屑："D:\\a\\b" -> "D: › a › b"。
/// 注：features 的 `format::path_segments`（task-10）合入后可替换为它（届时可按段做可点击导航）。
fn breadcrumb(path: &str) -> String {
	format::path_segments(path)
		.iter()
		.map(|(disp, _)| disp.as_str())
		.collect::<Vec<_>>()
		.join(" › ")
}

/// 结果表当前承载的内容类型。
#[derive(Debug, Clone, PartialEq)]
enum Mode {
	/// 普通文件搜索（双击打开）。
	Search,
	/// 目录占用聚合（双击=下钻该子目录）。
	Du { root: String },
}

struct AppState {
	search: SearchState,
	cfg: Config,
	hits: Vec<Hit>,
	/// 输入防抖：待发起的查询与其最后编辑时间（0 = 无待发起）。
	pending_query: String,
	pending_since_ms: u64,
	/// 每次编辑立即撤销旧请求的显示资格，包含防抖窗口和清空操作。
	active_search: Option<u64>,
	focus_results: bool,
	/// 首次 WM_TIMER 才做启动初始化（定时器绑定在 wm_create 之后）。
	bootstrapped: bool,
	/// 当前结果表模式。
	mode: Mode,
	/// 占用请求的独立代际号（与搜索代际互不干扰）。
	du_generation: u64,
	/// 最近查询（Everything 式搜索历史）。
	history: history::History,
}

#[derive(Clone)]
struct App {
	wnd: gui::WindowMain,
	txt_query: gui::Edit,
	btn_history: gui::Button,
	/// 行负载 = 结果序号（供键盘/右键按行定位，不依赖 ListView 的 uid）。
	list: gui::ListView<usize>,
	header_labels: Vec<gui::Label>,
	chips: Vec<gui::CheckBox>,
	btn_du: gui::Button,
	lbl_status: gui::Label,
	lbl_index: gui::Label,
	/// 深色画刷（裸句柄；进程退出由系统回收）。
	brush_bg: isize,
	brush_edit: isize,
	brush_header: isize,
	/// 结果表小图标列表（裸句柄）与「文件类型 -> 图标序号」缓存。
	icon_list: isize,
	icons: Rc<RefCell<std::collections::HashMap<String, i32>>>,
	client: Arc<FerClient>,
	tx: Sender<TaskMsg>,
	rx: Rc<RefCell<Receiver<TaskMsg>>>,
	state: Rc<RefCell<AppState>>,
}

/// 把窗口位置夹回虚拟屏幕。
///
/// 多显示器下负坐标是合法的（左侧副屏），所以不能用「x < 0 就重置」的粗暴规则；
/// 判据是窗口矩形与虚拟屏幕的交集面积是否达到 40%，不够就居中。
fn clamp_window_pos(x: i32, y: i32, w: i32, h: i32) -> (i32, i32) {
	use windows_sys::Win32::UI::WindowsAndMessaging::{
		GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
		SM_YVIRTUALSCREEN,
	};
	unsafe {
		let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
		let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
		let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
		let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
		let iw = (x + w).min(vx + vw) - x.max(vx);
		let ih = (y + h).min(vy + vh) - y.max(vy);
		let visible =
			iw > 0 && ih > 0 && (iw as i64 * ih as i64) * 5 >= (w as i64 * h as i64) * 2;
		if visible {
			(x, y)
		} else {
			(vx + (vw - w) / 2, vy + (vh - h) / 2)
		}
	}
}

/// 取一个文件类型的小图标并加入 ImageList，返回图标序号（失败 -1）。
///
/// 用 `SHGFI_USEFILEATTRIBUTES`：按扩展名取系统通用图标，不访问磁盘，毫秒级返回。
fn icon_index_for(icon_list: isize, path: &str, is_dir: bool) -> i32 {
	use windows_sys::Win32::Storage::FileSystem::{
		FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
	};
	use windows_sys::Win32::UI::Shell::{
		SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_SMALLICON, SHGFI_USEFILEATTRIBUTES,
	};
	use windows_sys::Win32::UI::WindowsAndMessaging::DestroyIcon;

	let mut shfi = unsafe { std::mem::zeroed::<SHFILEINFOW>() };
	let attrs = if is_dir {
		FILE_ATTRIBUTE_DIRECTORY
	} else {
		FILE_ATTRIBUTE_NORMAL
	};
	let wide = w::WString::from_str(path);
	let ok = unsafe {
		SHGetFileInfoW(
			wide.as_ptr(),
			attrs,
			&mut shfi,
			std::mem::size_of::<SHFILEINFOW>() as u32,
			SHGFI_ICON | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
		)
	};
	if ok == 0 || shfi.hIcon.is_null() {
		return -1;
	}
	let himgl = unsafe { w::HIMAGELIST::from_ptr(icon_list as *mut std::ffi::c_void) };
	let hicon = unsafe { w::HICON::from_ptr(shfi.hIcon) };
	let idx = himgl.AddIcon(&hicon).map(|i| i as i32).unwrap_or(-1);
	unsafe { DestroyIcon(shfi.hIcon) };
	idx
}

/// 后台线程回包后唤醒 UI 泵。
///
/// 从后台线程 `SetTimer` 且传入有效 hwnd 时，定时器绑定到窗口所在的 UI 线程；
/// 1ms 只是「尽快醒一次」，pump 处理完会自行 KillTimer。
fn wake_pump(hwnd_raw: isize) {
	unsafe {
		windows_sys::Win32::UI::WindowsAndMessaging::SetTimer(
			hwnd_raw as *mut std::ffi::c_void,
			TIMER_PUMP,
			1,
			None,
		);
	}
}

fn plain_key() -> bool {
	![co::VK::CONTROL, co::VK::SHIFT, co::VK::MENU].iter().any(|&key| w::GetKeyState(key).0)
}

impl App {
	fn create_and_run() -> w::AnyResult<i32> {
		let dark = theme::init_dark_mode();
		let cfg = Config::load();
		let (tx, rx) = mpsc::channel::<TaskMsg>();

		// 结果表的小图标列表；生命周期跟进程（forget 掉 guard，避免离开作用域即销毁）。
		let icon_list = {
			let himgl = w::HIMAGELIST::Create(w::SIZE::with(gui::dpi_x(16), gui::dpi_y(16)), co::ILC::COLOR32, 32, 32)
				.map_err(|e| e.to_string())?;
			let raw = himgl.ptr() as isize;
			std::mem::forget(himgl);
			raw
		};

		// 控件布局按默认逻辑尺寸计算；窗口几何（物理像素）在 bootstrap 里用 SetWindowPos 恢复。
		let win_w = 1180;
		let win_h = 720;

		// 编辑操作和方向键留给聚焦控件，避免干扰输入法和原生文本选择。
		let key = co::ACCELF::VIRTKEY;
		let ctrl = key | co::ACCELF::CONTROL;
		let accel = w::HACCEL::CreateAcceleratorTable(&[
			w::ACCEL { fVirt: key, key: co::VK::ESCAPE, cmd: menu::CMD_MODE_SEARCH },
			w::ACCEL { fVirt: ctrl, key: co::VK::CHAR_H, cmd: CMD_HISTORY_OPEN },
			w::ACCEL { fVirt: ctrl, key: co::VK::CHAR_F, cmd: CMD_FOCUS_SEARCH },
			w::ACCEL { fVirt: ctrl, key: co::VK::CHAR_L, cmd: CMD_FOCUS_SEARCH },
			w::ACCEL { fVirt: ctrl, key: co::VK::RETURN, cmd: menu::CMD_REVEAL },
			w::ACCEL { fVirt: key, key: co::VK::F5, cmd: menu::CMD_SEARCH_NOW },
			w::ACCEL { fVirt: key, key: co::VK::RETURN, cmd: CMD_ENTER_KEY },
		])?;

		let mut opts = gui::WindowMainOpts {
			title: TITLE_BASE,
			size: gui::dpi(win_w, win_h),
			menu: menu::build_menu_bar()?,
			accel_table: Some(accel),
			class_icon: gui::Icon::Id(1),
			..Default::default()
		};
		if dark {
			opts.class_bg_brush = gui::Brush::Handle(unsafe { w::HBRUSH::from_ptr(theme::solid(theme::BG)) });
		}
		let wnd = gui::WindowMain::new(opts);
		let button_width = 88;
		let txt_query = gui::Edit::new(&wnd, gui::EditOpts {
			position: gui::dpi(PAD, PAD),
			width: gui::dpi_x(win_w - PAD * 3 - button_width),
			height: gui::dpi_y(24),
			control_style: co::ES::AUTOHSCROLL,
			resize_behavior: (gui::Horz::Resize, gui::Vert::None),
			..Default::default()
		});

		let list = gui::ListView::<usize>::new(&wnd, gui::ListViewOpts {
			position: gui::dpi(0, RESULTS_Y + HEADER_H),
			size: gui::dpi(win_w, win_h - RESULTS_Y - HEADER_H - STATUS_H),
			control_style: co::LVS::REPORT | co::LVS::SHOWSELALWAYS | co::LVS::NOCOLUMNHEADER,
			control_ex_style: co::LVS_EX::FULLROWSELECT | co::LVS_EX::DOUBLEBUFFER
				| co::LVS_EX::LABELTIP | co::LVS_EX::INFOTIP,
			window_ex_style: co::WS_EX::default(),
			resize_behavior: (gui::Horz::Resize, gui::Vert::Resize),
			columns: &[
				(SEARCH_TITLES[0], gui::dpi_x(290)),
				(SEARCH_TITLES[1], gui::dpi_x(430)),
				(SEARCH_TITLES[2], gui::dpi_x(96)),
				(SEARCH_TITLES[3], gui::dpi_x(150)),
				(SEARCH_TITLES[4], gui::dpi_x(86)),
			],
			..Default::default()
		});
		let header_labels = Self::build_header_labels(&wnd);

		let button = |text: &str, y| gui::Button::new(&wnd, gui::ButtonOpts {
			text,
			position: gui::dpi(win_w - PAD - button_width, y),
			width: gui::dpi_x(button_width),
			height: gui::dpi_y(24),
			resize_behavior: (gui::Horz::Repos, gui::Vert::None),
			..Default::default()
		});
		let btn_history = button("最近搜索", PAD);
		let btn_du = button("占用分析", 36);
		let chips = Self::build_chips(&wnd);

		let status = |text: &str, right| gui::Label::new(&wnd, gui::LabelOpts {
			text,
			position: gui::dpi(PAD, win_h - STATUS_H),
			size: gui::dpi(win_w / 2 - PAD, STATUS_H),
			control_style: co::SS::CENTERIMAGE | co::SS::ENDELLIPSIS | co::SS::NOPREFIX
				| if right { co::SS::RIGHT } else { co::SS::LEFT },
			..Default::default()
		});
		let lbl_status = status("就绪", false);
		let lbl_index = status("", true);

		let state = Rc::new(RefCell::new(AppState {
			search: SearchState::new(cfg.limit),
			cfg,
			hits: Vec::new(),
			pending_query: String::new(),
			pending_since_ms: 0,
			active_search: None,
			focus_results: false,
			bootstrapped: false,
			mode: Mode::Search,
			du_generation: 0,
			history: history::History::load(20),
		}));

		let client = Arc::new(FerClient::new(
			&std::env::var("FER_GUI_ADDR").unwrap_or_else(|_| "127.0.0.1:19876".to_string()),
			HTTP_TIMEOUT,
		));

		let app = Self {
			wnd,
			txt_query,
			btn_history,
			list,
			header_labels,
			chips,
			btn_du,
			lbl_status,
			lbl_index,
			brush_bg: theme::solid(theme::BG) as isize,
			brush_edit: theme::solid(theme::EDIT_BG) as isize,
			brush_header: theme::solid(theme::HEADER_BG) as isize,
			icon_list,
			icons: Rc::new(RefCell::new(std::collections::HashMap::new())),
			client,
			tx,
			rx: Rc::new(RefCell::new(rx)),
			state,
		};

		{
			let (sort, desc, limit) = {
				let st = app.state.borrow();
				(
					SortKey::parse(&st.cfg.sort_key).unwrap_or(SortKey::Name),
					st.cfg.sort_desc,
					st.cfg.limit,
				)
			};
			let mut st = app.state.borrow_mut();
			st.search.set_sort(sort, desc);
			st.search.set_limit(limit);
		}

		app.events(dark);
		app.wnd.run_main(None)
	}

	fn build_chips(wnd: &gui::WindowMain) -> Vec<gui::CheckBox> {
		CHIP_DEFS
			.iter()
			.enumerate()
			.map(|(i, (label, _, _))| {
				gui::CheckBox::new(wnd, gui::CheckBoxOpts {
					text: label,
					position: gui::dpi(PAD + [0, 59, 132, 191, 264, 338][i], 36),
					size: gui::dpi(66, 24),
					control_style: co::BS::AUTOCHECKBOX | co::BS::PUSHLIKE,
					..Default::default()
				})
			})
			.collect()
	}

	fn build_header_labels(wnd: &gui::WindowMain) -> Vec<gui::Label> {
		SEARCH_TITLES
			.iter()
			.map(|title| {
				gui::Label::new(wnd, gui::LabelOpts {
					text: title,
					position: gui::dpi(0, RESULTS_Y),
					size: gui::dpi(120, HEADER_H),
					control_style: co::SS::LEFT | co::SS::CENTERIMAGE | co::SS::NOTIFY,
					..Default::default()
				})
			})
			.collect()
	}

	fn events(&self, dark: bool) {
		self.btn_history.on().bn_clicked({
			let app = self.clone();
			move || {
				app.show_history_menu();
				Ok(())
			}
		});
		self.txt_query.on().en_change({
			let app = self.clone();
			move || {
				app.on_query_changed();
				Ok(())
			}
		});

		// 菜单栏命令（ID 见 src/menu.rs；与右键菜单、历史菜单 ID 段互不相交）。
		for id in menu::ALL_COMMANDS {
			self.wnd.on().wm_command_acc_menu(id, {
				let app = self.clone();
				move || {
					app.menu_command(id);
					Ok(())
				}
			});
		}

		self.btn_du.on().bn_clicked({
			let app = self.clone();
			move || {
				let search = matches!(app.state.borrow().mode, Mode::Search);
				if search { app.analyze_selection(); } else { app.du_up(); }
				Ok(())
			}
		});

		for (i, chip) in self.chips.iter().enumerate() {
			chip.on().bn_clicked({
				let app = self.clone();
				move || {
					app.apply_chip(CHIP_DEFS[i].1, CHIP_DEFS[i].2);
					Ok(())
				}
			});
		}

		self.wnd.on().wm_close({
			let app = self.clone();
			move || {
				app.save_config();
				// 必须显式销毁窗口：winsafe 一旦有用户 WM_CLOSE 回调就短路 DefWindowProc
				// （而 WM_CLOSE 的默认处理正是 DestroyWindow），回调返回 0 不足以关窗 ——
				// 缺这一行的后果是点 X / Alt+F4 全都关不掉，进程永久驻留。
				// 销毁后由 winsafe 的 WM_NCDESTROY 默认处理 PostQuitMessage，run_main 才返回。
				let _ = app.wnd.hwnd().DestroyWindow();
				Ok(())
			}
		});

		self.txt_query.on_subclass().wm(co::WM::KEYDOWN, {
			let app = self.clone();
			move |p| {
				if p.wparam == co::VK::DOWN.raw() as usize && plain_key() {
					app.focus_first_result();
					return Ok(0);
				}
				Ok(unsafe { app.txt_query.hwnd().DefSubclassProc(p) })
			}
		});

		self.list.on_subclass().wm(co::WM::KEYDOWN, {
			let app = self.clone();
			move |p| {
				if p.wparam == co::VK::UP.raw() as usize && plain_key()
					&& app.list.items().focused().is_none_or(|it| it.index() == 0)
				{
					app.focus_query(false);
					return Ok(0);
				}
				Ok(unsafe { app.list.hwnd().DefSubclassProc(p) })
			}
		});

		self.list.on().lvn_item_activate({
			let app = self.clone();
			move |p: &w::NMITEMACTIVATE| {
				if let Some(index) = app.row_at(p.iItem) {
					app.activate(index);
				}
				Ok(())
			}
		});

		self.list.on().lvn_key_down({
			let app = self.clone();
			move |p: &w::NMLVKEYDOWN| {
				if w::GetKeyState(co::VK::CONTROL).0 && p.wVKey == co::VK::CHAR_C {
					app.act_copy(menu::CMD_COPY_PATH);
				} else if p.wVKey == co::VK::BACK {
					app.du_up();
				}
				Ok(())
			}
		});

		self.list.on().nm_r_click({
			let app = self.clone();
			move |p: &w::NMITEMACTIVATE| -> w::AnyResult<i32> {
				app.on_context_menu(p.iItem, p.ptAction);
				Ok(0)
			}
		});

		// 加速键命令（Ctrl+H 历史、Enter 搜索/打开）
		self.wnd.on().wm_command_acc_menu(CMD_HISTORY_OPEN, {
			let app = self.clone();
			move || {
				app.show_history_menu();
				Ok(())
			}
		});

		self.wnd.on().wm_command_acc_menu(CMD_FOCUS_SEARCH, {
			let app = self.clone();
			move || {
				app.focus_query(true);
				Ok(())
			}
		});

		self.wnd.on().wm_command_acc_menu(CMD_ENTER_KEY, {
			let app = self.clone();
			move || {
				if let Some(focus) = w::HWND::GetFocus() {
					if focus == *app.txt_query.hwnd() {
						app.trigger_search_now();
					} else if focus == *app.list.hwnd() {
						if let Some(index) = app.focused_index() {
							app.activate(index);
						}
					} else {
						// 仅剩按钮和复选框，回车应当执行聚焦控件的命令。
						unsafe { focus.SendMessage(w::msg::BmClick {}); }
					}
				}
				Ok(())
			}
		});

		self.wnd.on().wm_get_min_max_info(|p| {
			p.info.ptMinTrackSize = w::POINT { x: gui::dpi_x(544), y: gui::dpi_y(280) };
			Ok(())
		});
		self.wnd.on().wm_size({
			let app = self.clone();
			move |_| {
				app.layout();
				Ok(())
			}
		});

		self.list.on().lvn_column_click({
			let app = self.clone();
			move |p: &w::NMLISTVIEW| {
				app.on_column_click(p.iSubItem as usize);
				Ok(())
			}
		});
		for (index, label) in self.header_labels.iter().enumerate() {
			label.on().stn_clicked({
				let app = self.clone();
				move || {
					app.on_column_click(index);
					Ok(())
				}
			});
		}

		if dark {
			self.dark_events();
		}
		self.wnd.on().wm_create({
			let app = self.clone();
			move |_p: w::msg::WmCreate| -> w::AnyResult<i32> {
				use windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW;
				const LVM_SETIMAGELIST: u32 = 0x1003;
				const EM_SETCUEBANNER: u32 = 0x1501;
				const EM_SETMARGINS: u32 = 0x00d3;
				if dark {
					app.apply_dark_theme();
				} else {
					theme::apply_control(app.list.hwnd().ptr(), "Explorer");
				}
				let hint = w::WString::from_str("搜索文件和文件夹");
				unsafe {
					SendMessageW(app.list.hwnd().ptr(), LVM_SETIMAGELIST, 1, app.icon_list);
					SendMessageW(app.txt_query.hwnd().ptr(), EM_SETCUEBANNER, 1, hint.as_ptr() as isize);
					SendMessageW(app.txt_query.hwnd().ptr(), EM_SETMARGINS, 3, gui::dpi_x(5) as isize * 0x10001);
				}
				app.start_timers();
				Ok(0)
			}
		});

		self.wnd.on().wm_timer(TIMER_PUMP, {
			let app = self.clone();
			move || {
				app.pump();
				Ok(())
			}
		});

		self.wnd.on().wm_timer(TIMER_STATS, {
			let app = self.clone();
			move || {
				app.refresh_index_info();
				Ok(())
			}
		});
	}

	fn dark_events(&self) {
		self.wnd.on().wm_ctl_color_btn({
			let app = self.clone();
			move |p| {
				unsafe {
					use windows_sys::Win32::Graphics::Gdi::{SetBkColor, SetBkMode, SetTextColor};
					SetTextColor(p.hdc.ptr(), theme::FG);
					SetBkColor(p.hdc.ptr(), theme::BG);
					SetBkMode(p.hdc.ptr(), 1);
					Ok(w::HBRUSH::from_ptr(app.brush_bg as *mut _))
				}
			}
		});
		self.wnd.on().wm_ctl_color_edit({
			let app = self.clone();
			move |p| {
				unsafe {
					use windows_sys::Win32::Graphics::Gdi::{SetBkColor, SetTextColor};
					SetTextColor(p.hdc.ptr(), theme::EDIT_FG);
					SetBkColor(p.hdc.ptr(), theme::EDIT_BG);
					Ok(w::HBRUSH::from_ptr(app.brush_edit as *mut _))
				}
			}
		});
		self.wnd.on().wm_ctl_color_static({
			let app = self.clone();
			move |p| {
				unsafe {
					use windows_sys::Win32::Graphics::Gdi::{SetBkColor, SetTextColor};
					let is_header = app
						.header_labels
						.iter()
						.any(|label| label.hwnd().ptr() == p.hwnd.ptr());
					let (text, back, brush) = if is_header {
						(theme::FG_DIM, theme::HEADER_BG, app.brush_header)
					} else {
						(theme::FG_DIM, theme::BG, app.brush_bg)
					};
					SetTextColor(p.hdc.ptr(), text);
					SetBkColor(p.hdc.ptr(), back);
					Ok(w::HBRUSH::from_ptr(brush as *mut _))
				}
			}
		});
		if let Some(header) = self.list.header() {
			let app = self.clone();
			header.on().nm_custom_draw(move |p| {
				use winsafe::co::{CDDS, CDRF};
				if p.dwDrawStage == CDDS::PREPAINT {
					return Ok(CDRF::NOTIFYITEMDRAW);
				}
				if p.dwDrawStage == CDDS::ITEMPREPAINT {
					unsafe {
						use windows_sys::Win32::Graphics::Gdi::{DrawTextW, FillRect, SetBkMode, SetTextColor};
						let mut rc = windows_sys::Win32::Foundation::RECT {
							left: p.rc.left,
							top: p.rc.top,
							right: p.rc.right,
							bottom: p.rc.bottom,
						};
						FillRect(p.hdc.ptr(), &rc, app.brush_bg as *mut _);
						SetTextColor(p.hdc.ptr(), theme::FG_DIM);
						SetBkMode(p.hdc.ptr(), 1);
						let index = p.dwItemSpec;
						let mut title = match &app.state.borrow().mode {
							Mode::Search => SEARCH_TITLES[index],
							Mode::Du { .. } => ["名称", "路径", "大小", "文件数", "占用"][index],
						}.to_string();
						let (sort, desc) = app.state.borrow().search.sort();
						let active = match sort {
							SortKey::Name => 0,
							SortKey::Path => 1,
							SortKey::Size => 2,
							SortKey::Mtime => 3,
							_ => usize::MAX,
						};
						if matches!(app.state.borrow().mode, Mode::Search) && active == index {
							title.push_str(if desc { "  ↓" } else { "  ↑" });
						}
						let text = w::WString::from_str(&title);
						DrawTextW(p.hdc.ptr(), text.as_ptr(), -1, &mut rc, 0x0020 | 0x0004 | 0x0800);
					}
					return Ok(CDRF::SKIPDEFAULT);
				}
				Ok(CDRF::DODEFAULT)
			});
		}
		self.list.on().nm_custom_draw(|p| {
			use winsafe::co::{CDDS, CDRF};
			if p.mcd.dwDrawStage == CDDS::PREPAINT {
				return Ok(CDRF::NOTIFYITEMDRAW);
			}
			if p.mcd.dwDrawStage == CDDS::ITEMPREPAINT {
				let selected = p.mcd.uItemState.raw() & winsafe::co::CDIS::SELECTED.raw() != 0;
				p.clrText = unsafe { w::COLORREF::from_raw(theme::FG) };
				p.clrTextBk = unsafe {
					w::COLORREF::from_raw(if selected { theme::SELECT } else { theme::LIST_BG })
				};
				return Ok(CDRF::NEWFONT);
			}
			Ok(CDRF::DODEFAULT)
		});
	}

	fn apply_dark_theme(&self) {
		use windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW;
		theme::apply_window(self.wnd.hwnd().ptr());
		theme::apply_control(self.list.hwnd().ptr(), "DarkMode_Explorer");
		if let Some(header) = self.list.header() {
									theme::apply_control(header.hwnd().ptr(), "DarkMode_ItemsView");
		}
		for control in [self.txt_query.hwnd(), self.btn_history.hwnd(), self.btn_du.hwnd()] {
			theme::apply_control(control.ptr(), "DarkMode_Explorer");
		}
		for chip in &self.chips {
			theme::apply_control(chip.hwnd().ptr(), "DarkMode_Explorer");
		}
		const LVM_SETBKCOLOR: u32 = 0x1001;
		const LVM_SETTEXTCOLOR: u32 = 0x1024;
		const LVM_SETTEXTBKCOLOR: u32 = 0x1026;
		unsafe {
			SendMessageW(self.list.hwnd().ptr(), LVM_SETBKCOLOR, 0, theme::LIST_BG as isize);
			SendMessageW(self.list.hwnd().ptr(), LVM_SETTEXTCOLOR, 0, theme::FG as isize);
			SendMessageW(self.list.hwnd().ptr(), LVM_SETTEXTBKCOLOR, 0, theme::LIST_BG as isize);
		}
	}

	fn focus_query(&self, select_all: bool) {
		self.state.borrow_mut().focus_results = false;
		self.txt_query.hwnd().SetFocus();
		if select_all {
			self.txt_query.set_selection(0, -1);
		}
	}

	fn focus_first_result(&self) {
		let mut st = self.state.borrow_mut();
		if st.pending_since_ms != 0 || st.active_search.is_some() {
			st.focus_results = true;
			return;
		}
		drop(st);
		if self.list.items().count() > 0 {
			let row = self.list.items().get(0);
			let _ = self.list.items().select_all(false);
			let _ = row.select(true);
			let _ = row.focus();
			let _ = row.ensure_visible();
			self.list.hwnd().SetFocus();
		}
	}

	/// 应用/取消一个快捷筛选 chip。
	///
	/// 语义是**开关**而非追加：已存在则移除；不存在则加入，并先剔除同组互斥项。
	/// 互斥剔除只针对本组已定义的 chip 值，用户手写的同前缀条件（如 `dm:2020-01-01`）不动。
	fn apply_chip(&self, term: &str, group: Option<&str>) {
		let cur = self.txt_query.text().unwrap_or_default();
		let mut tokens: Vec<String> =
			cur.split_whitespace().map(|t| t.to_string()).collect();

		let present = tokens.iter().any(|t| t.eq_ignore_ascii_case(term));

		if present {
			tokens.retain(|t| !t.eq_ignore_ascii_case(term));
		} else {
			if let Some(group) = group {
				let group_terms: Vec<&str> = CHIP_DEFS
					.iter()
					.filter(|(_, _, g)| *g == Some(group))
					.map(|(_, t, _)| *t)
					.collect();
				tokens.retain(|t| !group_terms.iter().any(|gt| t.eq_ignore_ascii_case(gt)));
			}
			tokens.push(term.to_string());
		}

		let next = tokens.join(" ");
		let _ = self.txt_query.set_text(&next);
		self.focus_query(false);
		self.txt_query.set_selection(-1, -1);
		self.trigger_search_now();
	}

	/// 让 chip 的按下态与查询串保持一致（用户手改查询串也会反映）。
	fn sync_chip_states(&self) {
		let cur = self.txt_query.text().unwrap_or_default();
		let tokens: Vec<&str> = cur.split_whitespace().collect();
		for (chip, (_, term, _)) in self.chips.iter().zip(CHIP_DEFS.iter()) {
			chip.set_check(tokens.iter().any(|t| t.eq_ignore_ascii_case(term)));
		}
	}

	/// 关闭时落盘：上次查询 / 排序 / limit（窗口几何在下一批补）。
	fn save_config(&self) {
		let mut cfg = self.state.borrow().cfg.clone();
		cfg.last_query = self.txt_query.text().unwrap_or_default();
		{
			let st = self.state.borrow();
			let (sort, desc) = st.search.sort();
			cfg.sort_key = sort.as_str().to_string();
			cfg.sort_desc = desc;
			cfg.limit = st.search.limit();
		}
		if let Ok(rc) = self.wnd.hwnd().GetWindowRect() {
			cfg.win_x = rc.left;
			cfg.win_y = rc.top;
			cfg.win_w = rc.right - rc.left;
			cfg.win_h = rc.bottom - rc.top;
		}
		{
			let st = self.state.borrow();
			let _ = st.history.save();
		}
		self.state.borrow_mut().cfg = cfg.clone();
		let _ = cfg.save();
	}

	/// 输入变化：登记待发起（由 WM_TIMER 做防抖）。
	fn on_query_changed(&self) {
		let text = self.txt_query.text().unwrap_or_default();
		{
			let mut st = self.state.borrow_mut();
			st.active_search = None;
			st.focus_results = false;
			st.pending_since_ms = if text.trim().is_empty() { 0 } else { query::now_ms() };
			st.pending_query = text;
		}
		self.sync_chip_states();
		if self.state.borrow().pending_since_ms == 0 {
			self.clear_results();
		} else {
			let _ = self.wnd.hwnd().SetTimer(TIMER_PUMP, TIMER_PUMP_MS, None);
		}
	}

	/// 立即搜索（按钮 / Enter）。
	fn trigger_search_now(&self) {
		let text = self.txt_query.text().unwrap_or_default();
		{
			let mut st = self.state.borrow_mut();
			st.pending_since_ms = 0;
			st.pending_query = text.clone();
		}
		self.start_search(text.trim());
	}

	fn start_search(&self, query: &str) {
		if query.is_empty() {
			self.clear_results();
			return;
		}
		self.search_view();
		let req = {
			let mut st = self.state.borrow_mut();
			st.history.push(query);
			let req = st.search.begin(query);
			st.active_search = Some(req.generation);
			req
		};
		self.set_status("正在搜索…");
		let tx = self.tx.clone();
		let client = self.client.clone();
		let hwnd_raw = self.wnd.hwnd().ptr() as isize;
		self.wnd.spawn_thread(move || {
			let result = client
				.search(&req.query, req.limit, Some(req.sort.as_str()), req.desc)
				.map_err(|e| e.to_string());
			let _ = tx.send(TaskMsg::Search { generation: req.generation, result });
			wake_pump(hwnd_raw);
			Ok(())
		});
	}

	fn open_result(&self, index: usize, reveal: bool) {
		let Some(path) = self.selected_path(index) else { return };
		let result = if reveal {
			actions::reveal_in_explorer(&path)
		} else {
			actions::open_file(&path)
		};
		if let Err(e) = result {
			self.set_status(&format!("{}失败：{e}", if reveal { "定位" } else { "打开" }));
		}
	}

	/// 菜单栏与右键菜单共用的命令分派。
	fn menu_command(&self, id: u16) {
		match id {
			menu::CMD_OPEN | menu::CMD_REVEAL => {
				if let Some(index) = self.focused_index() {
					self.open_result(index, id == menu::CMD_REVEAL);
				} else {
					self.set_status("请先选择文件或文件夹");
				}
			}
			menu::CMD_COPY_PATH | menu::CMD_COPY_NAME | menu::CMD_COPY_DIR => self.act_copy(id),
			menu::CMD_DU_ANALYZE => self.analyze_selection(),
			menu::CMD_DU_UP => self.du_up(),
			menu::CMD_MODE_SEARCH => self.exit_du(),
			menu::CMD_REBUILD => self.rebuild_index(),
			menu::CMD_RESCAN => self.rescan_index(),
			menu::CMD_START_SERVE => self.start_serve(),
			menu::CMD_OPEN_CONFIG_DIR => self.open_config_dir(),
			menu::CMD_CLEAR => {
				let _ = self.txt_query.set_text("");
				self.clear_results();
				self.focus_query(false);
			}
			menu::CMD_SEARCH_NOW => self.trigger_search_now(),
			menu::CMD_ABOUT => self.show_about(),
			menu::CMD_EXIT => {
				self.save_config();
				let _ = self.wnd.hwnd().DestroyWindow();
			}
			_ => {}
		}
	}

	fn act_copy(&self, id: u16) {
		let st = self.state.borrow();
		let paths: Vec<_> = self.list.items().iter_selected().filter_map(|row| {
			let index = *row.data().borrow();
			let path = &st.hits.get(index)?.path;
			Some(match id {
				menu::CMD_COPY_NAME => format::file_name(path),
				menu::CMD_COPY_DIR => format::parent_dir(path),
				_ => path.as_str(),
			})
		}).collect();
		if paths.is_empty() {
			self.set_status("请先选择文件或文件夹");
			return;
		}
		match actions::copy_to_clipboard(&paths.join("\r\n")) {
			Ok(()) => self.set_status(&format!("{} · 已复制 {} 项", menu::command_label(id), paths.len())),
			Err(e) => self.set_status(&format!("复制失败：{e}")),
		}
	}

	/// 全量重扫（比 rebuild 更重：serve 进程内重建，通常需要管理员）。
	fn rescan_index(&self) {
		let answer = self
			.wnd
			.hwnd()
			.MessageBox(
				"全量重扫由 serve 进程执行（通常需要管理员权限），耗时更长。\n\n确定继续？",
				"fer GUI - 全量重扫",
				co::MB::YESNO | co::MB::ICONQUESTION,
			)
			.unwrap_or(co::DLGID::NO);
		if answer != co::DLGID::YES {
			return;
		}
		self.set_status("已请求全量重扫…");
		let tx = self.tx.clone();
		let client = self.client.clone();
		let hwnd_raw = self.wnd.hwnd().ptr() as isize;
		self.wnd.spawn_thread(move || {
			let line = match client.rescan() {
				Ok(()) => "全量重扫请求已提交".to_string(),
				Err(e) => format!("全量重扫失败：{e}"),
			};
			let _ = tx.send(TaskMsg::IndexInfo(line));
			wake_pump(hwnd_raw);
			Ok(())
		});
	}

	fn open_config_dir(&self) {
		let dir = config::Config::dir();
		let _ = std::fs::create_dir_all(&dir);
		let _ = std::process::Command::new("explorer").arg(&dir).spawn();
		self.set_status(&format!("已打开配置目录：{}", dir.display()));
	}

	fn show_about(&self) {
		let text = format!(
			"fer GUI —— fer（File Express Retriever）的 Windows 原生前端\n\n\
			 搜索语法（与 fer 一致）：\n\
			   foo              文件名子串\n\
			   *.rs             通配符\n\
			   ext:rs,png       扩展名\n\
			   size:>1mb        大小\n\
			   dm:thisweek      修改时间\n\
			   parent:D:\\proj  该目录子树\n\
			   !hidden:true     取反\n\n\
			 快捷键：Ctrl+F 搜索 · Ctrl+H 最近查询 · Ctrl+C 复制路径\n\
			         Enter 打开或下钻 · Ctrl+Enter 定位\n\
			         Backspace 返回上级 · Esc 退出占用视图\n\n\
			 配置：{}\n历史：{}",
			config::Config::path().display(),
			history::history_path().display(),
		);
		let _ = self
			.wnd
			.hwnd()
			.MessageBox(&text, "关于 fer GUI", co::MB::OK | co::MB::ICONINFORMATION);
	}

	/// 重建索引：先两步确认，再 POST /api/rebuild（serve 转交给已提权的 monitor）。
	fn rebuild_index(&self) {
		let answer = self
			.wnd
			.hwnd()
			.MessageBox(
				"重建索引会重扫本卷 $MFT（约 20 秒），期间搜索结果可能短暂不完整。\n\n确定继续？",
				"fer GUI - 重建索引",
				co::MB::YESNO | co::MB::ICONQUESTION,
			)
			.unwrap_or(co::DLGID::NO);
		if answer != co::DLGID::YES {
			return;
		}
		self.set_status("已请求重建索引（后台执行，完成后结果会自动刷新）…");
		let tx = self.tx.clone();
		let client = self.client.clone();
		let hwnd_raw = self.wnd.hwnd().ptr() as isize;
		self.wnd.spawn_thread(move || {
			let line = match client.rebuild() {
				Ok(()) => "重建请求已提交（monitor 正在重扫本卷）".to_string(),
				Err(e) => format!("重建失败：{e}"),
			};
			let _ = tx.send(TaskMsg::IndexInfo(line));
			wake_pump(hwnd_raw);
			Ok(())
		});
	}

	/// 一键拉起 fer serve（后台线程；ensure_serve 最长阻塞 8s）。
	fn start_serve(&self) {
		self.set_status("正在启动 fer serve…");
		let tx = self.tx.clone();
		let addr = self.client.addr().to_string();
		let hwnd_raw = self.wnd.hwnd().ptr() as isize;
		self.wnd.spawn_thread(move || {
			let st = serve_ctl::ensure_serve(&addr, Duration::from_secs(2), 8000);
			let _ = tx.send(TaskMsg::ServeUp(st));
			wake_pump(hwnd_raw);
			Ok(())
		});
	}

	/// 进入占用视图（Everything 式：由工具栏按钮/右键菜单/视图菜单触发，**不改查询框**）。
	fn enter_du(&self, root: &str) {
		let root = format::normalize_dir(root);
		if root.is_empty() {
			self.set_status("占用分析：请先在结果里选中一个文件夹");
			return;
		}
		let generation = {
			let mut st = self.state.borrow_mut();
			st.du_generation = st.du_generation.wrapping_add(1);
			st.mode = Mode::Du { root: root.clone() };
			st.pending_since_ms = 0;
			st.active_search = None;
			st.focus_results = false;
			st.du_generation
		};
		let _ = self.btn_du.hwnd().SetWindowText("返回上级");
		self.clear_rows();
		self.update_sort_arrow();
		let _ = self.wnd.hwnd().SetWindowText(&format!("{TITLE_BASE} - 占用分析"));
		self.set_status(&format!("正在分析占用：{root} …"));
		let tx = self.tx.clone();
		let client = self.client.clone();
		let path = root.clone();
		let hwnd_raw = self.wnd.hwnd().ptr() as isize;
		self.wnd.spawn_thread(move || {
			let result = client
				.du(&path, Some(1), Some(300), false)
				.map_err(|e| e.to_string());
			let _ = tx.send(TaskMsg::Du { generation, result });
			wake_pump(hwnd_raw);
			Ok(())
		});
	}

	/// 占用视图返回上一级（到根则退出占用视图）。
	fn du_up(&self) {
		let root = match self.state.borrow().mode.clone() {
			Mode::Du { root } => root,
			Mode::Search => return,
		};
		match format::parent_of(&root) {
			Some(parent) => self.enter_du(&parent),
			None => self.exit_du(),
		}
	}

	fn search_view(&self) {
		if matches!(self.state.borrow().mode, Mode::Du { .. }) {
			self.state.borrow_mut().mode = Mode::Search;
			let _ = self.btn_du.hwnd().SetWindowText("占用分析");
			let _ = self.wnd.hwnd().SetWindowText(TITLE_BASE);
			self.set_column_titles(SEARCH_TITLES);
			self.update_sort_arrow();
			self.clear_rows();
		}
	}

	fn exit_du(&self) {
		if matches!(self.state.borrow().mode, Mode::Du { .. }) {
			self.search_view();
			self.trigger_search_now();
		}
		self.focus_query(true);
	}

	/// 对「选中行的目录」做占用分析：选中的是目录就用它，是文件就用它所在目录；无选中则提示。
	fn analyze_selection(&self) {
		let Some(idx) = self.focused_index().or_else(|| {
			let st = self.state.borrow();
			if st.hits.is_empty() { None } else { Some(0) }
		}) else {
			self.set_status("占用分析：请先选中一个文件夹");
			return;
		};
		let (path, is_dir) = {
			let st = self.state.borrow();
			match st.hits.get(idx) {
				Some(h) => (h.path.clone(), h.is_dir),
				None => return,
			}
		};
		if is_dir {
			self.enter_du(&path);
		} else {
			self.enter_du(format::parent_dir(&path));
		}
	}

	/// 渲染目录占用结果（复用同一张表：名称/路径/大小/文件数/占用 —— 第 5 列是分配簇字节，
	/// /api/du 的 children 不提供子目录数）。
	fn render_du(&self, res: &ferapi::DuResult) {
		self.set_column_titles(["名称", "路径", "大小", "文件数", "占用"]);
		self.list.set_redraw(false);
		let _ = self.list.items().delete_all();
		let mut hits: Vec<Hit> = Vec::with_capacity(res.children.len());
		for node in &res.children {
			let name = format::file_name(&node.path).to_string();
			let size = format::human_size(node.size);
			let files = format::human_count(node.files);
			let allocated = format::human_size(node.allocated);
			let _ = self
				.list
				.items()
				.add(&[name, node.path.clone(), size, files, allocated], None, hits.len());
			hits.push(Hit {
				path: node.path.clone(),
				is_dir: true,
				size: node.size,
				allocated: node.allocated,
				mtime: 0,
				ctime: 0,
				flags: 0,
			});
		}
		self.list.set_redraw(true);
		self.state.borrow_mut().hits = hits;
		self.set_status(&format!(
			"占用 {} ［{}］ —— 合计 {}（分配 {}）· {} 文件 · {} 目录{}",
			breadcrumb(&res.root),
			res.root,
			format::human_size(res.total_bytes),
			format::human_size(res.total_allocated),
			format::human_count(res.files),
			format::human_count(res.dirs),
			if res.truncated { " · 已截断" } else { "" },
		));
	}

	fn clear_rows(&self) {
		let _ = self.list.items().delete_all();
		self.state.borrow_mut().hits.clear();
	}

	fn clear_results(&self) {
		self.search_view();
		{
			let mut st = self.state.borrow_mut();
			st.active_search = None;
			st.pending_since_ms = 0;
			st.focus_results = false;
		}
		self.clear_rows();
		self.set_status("就绪");
	}

	fn start_timers(&self) {
		// 泵按「空闲低频 + 按需加速」运行：空闲 5Hz 兜底，输入防抖期间 40ms，
		// 后台回包时 wake_pump 拉到 1ms 立即处理。常驻 25Hz 空泵实测占 0.94% 单核。
		let _ = self.wnd.hwnd().SetTimer(TIMER_PUMP, 1, None);
		let _ = self.wnd.hwnd().SetTimer(TIMER_STATS, TIMER_STATS_MS, None);
	}

	/// 窗口创建并进入消息循环后的首次初始化（此时 hwnd 有效，spawn_thread 的回包才送得到）。
	fn bootstrap(&self) {
		// 恢复上次窗口位置与尺寸（存的是物理像素，直接喂 SetWindowPos）。
		let cfg = self.state.borrow().cfg.clone();
		if cfg.win_x != i32::MIN && cfg.win_w >= 400 && cfg.win_h >= 300 {
			// 显示器布局可能已变（拔掉副屏/改分辨率），旧坐标可能整窗落在屏幕外。
			let (px, py) = clamp_window_pos(cfg.win_x, cfg.win_y, cfg.win_w, cfg.win_h);
			let _ = self.wnd.hwnd().SetWindowPos(
				w::HwndPlace::None,
				w::POINT { x: px, y: py },
				w::SIZE { cx: cfg.win_w, cy: cfg.win_h },
				co::SWP::NOZORDER | co::SWP::NOACTIVATE,
			);
		}
		self.refresh_index_info();
		self.update_sort_arrow();
		self.layout();
		if !cfg.last_query.is_empty() && self.txt_query.text().is_ok_and(|s| s.is_empty()) {
			let _ = self.txt_query.set_text(&cfg.last_query);
			self.trigger_search_now();
		}
		self.focus_query(true);
	}

	/// WM_TIMER：消费后台消息 + 防抖到期发起搜索。
	fn pump(&self) {
		let first = {
			let mut st = self.state.borrow_mut();
			if st.bootstrapped {
				false
			} else {
				st.bootstrapped = true;
				true
			}
		};
		if first {
			self.bootstrap();
		}

		let now = query::now_ms();
		let due = {
			let mut st = self.state.borrow_mut();
			if st.pending_since_ms != 0 && now.saturating_sub(st.pending_since_ms) >= DEBOUNCE_MS {
				let q = std::mem::take(&mut st.pending_query);
				st.pending_since_ms = 0;
				Some(q)
			} else {
				None
			}
		};
		if let Some(q) = due {
			let q = q.trim().to_string();
			self.start_search(&q);
		}

		loop {
			let msg = self.rx.borrow().try_recv();
			match msg {
				Ok(m) => self.handle(m),
				Err(_) => break,
			}
		}

		// 按当前是否有防抖待办决定下一拍频率；SetTimer 对已存在的 id 会重置间隔。
		let interval = if self.state.borrow().pending_since_ms != 0 {
			TIMER_PUMP_MS
		} else {
			TIMER_IDLE_MS
		};
		let _ = self.wnd.hwnd().SetTimer(TIMER_PUMP, interval, None);
	}

	fn handle(&self, msg: TaskMsg) {
		match msg {
			TaskMsg::Search { generation, result } => {
				let focus = {
					let mut st = self.state.borrow_mut();
					if st.active_search != Some(generation) || !st.search.accept(generation) {
						return;
					}
					st.active_search = None;
					std::mem::take(&mut st.focus_results)
				};
				match result {
					Ok(res) => {
						self.render(res);
						if focus && w::HWND::GetFocus().is_some_and(|h| h == *self.txt_query.hwnd()) {
							self.focus_first_result();
						}
					}
					Err(e) => {
						self.clear_rows();
						self.set_status(&format!("请求失败：{e}"));
					}
				}
			}
			TaskMsg::Du { generation, result } => {
				if !matches!(self.state.borrow().mode, Mode::Du { .. })
					|| generation != self.state.borrow().du_generation {
					return; // 过期占用响应（用户已切换目录）
				}
				match result {
					Ok(res) => self.render_du(&res),
					Err(e) => self.set_status(&format!("占用查询失败：{e}")),
				}
			}
			TaskMsg::ServeUp(st) => {
				self.set_status(&st.detail);
				self.refresh_index_info();
			}
			TaskMsg::IndexInfo(line) => {
				let _ = self.lbl_index.hwnd().SetWindowText(&line);
			}
		}
	}

	/// 切换表头列标题（搜索模式 / du 模式语义不同）。
	fn set_column_titles(&self, titles: [&str; 5]) {
		if let Ok(cols) = self.list.cols().iter() {
			for (i, col) in cols.enumerate() {
				if let Some(t) = titles.get(i) {
					let _ = col.set_title(t);
				}
			}
		}
		for (label, title) in self.header_labels.iter().zip(titles) {
			let _ = label.hwnd().SetWindowText(title);
		}
		self.update_header_labels();
	}

	/// 按「文件类型」缓存图标序号；同一扩展名只取一次。
	fn icon_for(&self, key: &str, path: &str, is_dir: bool) -> i32 {
		if let Some(v) = self.icons.borrow().get(key) {
			return *v;
		}
		let idx = icon_index_for(self.icon_list, path, is_dir);
		self.icons.borrow_mut().insert(key.to_string(), idx);
		idx
	}

	fn layout(&self) {
		let Ok(rc) = self.wnd.hwnd().GetClientRect() else { return };
		if rc.right == 0 || self.list.hwnd().ptr().is_null() {
			return;
		}
		let pad = gui::dpi_x(PAD);
		let split = (rc.right / 2).max(rc.right - gui::dpi_x(380));
		let height = gui::dpi_y(STATUS_H);
		for (label, left, right) in [
			(&self.lbl_status, pad, split - pad),
			(&self.lbl_index, split, rc.right - pad),
		] {
			let _ = label.hwnd().SetWindowPos(
				w::HwndPlace::None,
				w::POINT { x: left, y: rc.bottom - height },
				w::SIZE { cx: right - left, cy: height },
				co::SWP::NOZORDER | co::SWP::NOACTIVATE,
			);
		}
		self.layout_header();
		self.layout_columns();
	}

	fn layout_header(&self) {
		let Ok(cols) = self.list.cols().iter() else { return };
		let mut left = 0;
		for (label, col) in self.header_labels.iter().zip(cols) {
			let Ok(width) = col.width() else { continue };
			let _ = label.hwnd().SetWindowPos(
				w::HwndPlace::None,
				w::POINT { x: left, y: gui::dpi_y(RESULTS_Y) },
				w::SIZE { cx: width as i32, cy: gui::dpi_y(HEADER_H) },
				co::SWP::NOZORDER | co::SWP::NOACTIVATE,
			);
			left += width as i32;
		}
	}

	fn layout_columns(&self) {
		let Ok(rc) = self.list.hwnd().GetClientRect() else { return };
		let Ok(cols) = self.list.cols().iter() else { return };
		let fixed: i32 = cols.filter(|col| col.index() != 1)
			.filter_map(|col| col.width().ok()).map(|w| w as i32).sum();
		let width = (rc.right - fixed).max(gui::dpi_x(160));
		let dir = self.list.cols().get(1);
		if dir.width().ok() != Some(width as u32) {
			let _ = dir.set_width(width);
		}
	}

	fn render(&self, res: SearchResult) {
		self.list.set_redraw(false);
		let _ = self.list.items().delete_all();
		let mut shown = 0usize;
		for (index, hit) in res.hits.iter().enumerate() {
			let name = format::file_name(&hit.path).to_string();
			// 名称已含路径最后一段；这里只放所在目录，避免两列重复且都被截断。
			let dir = format::parent_of(&hit.path).unwrap_or_default();
			let size = if hit.is_dir { String::new() } else { format::human_size(hit.size) };
			let mtime = format::format_time(hit.mtime);
			let kind = if hit.is_dir {
				"文件夹".to_string()
			} else {
				std::path::Path::new(&hit.path)
					.extension()
					.and_then(|e| e.to_str())
					.map(|e| e.to_ascii_lowercase())
					.unwrap_or_default()
			};
			let icon = self.icon_for(&kind, &hit.path, hit.is_dir);
			let icon_opt = if icon >= 0 { Some(icon as u32) } else { None };
			if self.list.items().add(&[name, dir, size, mtime, kind], icon_opt, index).is_ok() {
				shown += 1;
			}
		}
		self.list.set_redraw(true);
		self.state.borrow_mut().hits = res.hits;
		self.layout_columns();

		let status = match &res.error {
			Some(err) => format!("查询出错：{err}"),
			None if shown == 0 && res.total == 0 => "没有匹配的文件或文件夹".to_string(),
			None if shown == res.total as usize => format!("{} 个对象  ·  {} ms", format::human_count(res.total), res.took_ms),
			None => format!("{} 个对象（显示 {}）  ·  {} ms", format::human_count(res.total), shown, res.took_ms),
		};
		self.set_status(&status);
		self.update_sort_arrow();
	}

	fn set_status(&self, text: &str) {
		let _ = self.lbl_status.hwnd().SetWindowText(text);
	}

	// ---------------- 行交互 ----------------

	/// 当前聚焦行号（行负载即结果序号）。
	fn focused_index(&self) -> Option<usize> {
		let item = self.list.items().focused()?;
		let data = item.data();
		let idx = *data.borrow();
		Some(idx)
	}

	fn selected_path(&self, index: usize) -> Option<String> {
		let st = self.state.borrow();
		st.hits.get(index).map(|h| h.path.clone())
	}

	fn activate(&self, index: usize) {
		if matches!(self.state.borrow().mode, Mode::Du { .. }) {
			if let Some(path) = self.selected_path(index) {
				self.enter_du(&path);
			}
		} else {
			self.open_result(index, false);
		}
	}

	fn row_at(&self, view_index: i32) -> Option<usize> {
		let index = u32::try_from(view_index).ok()?;
		if index >= self.list.items().count() {
			return None;
		}
		Some(*self.list.items().get(index).data().borrow())
	}

	fn on_context_menu(&self, view_index: i32, pt: w::POINT) {
		if self.row_at(view_index).is_none() {
			return;
		}
		let item = self.list.items().get(view_index as u32);
		let _ = item.select(true);
		let _ = item.focus();
		self.show_context_menu(pt);
	}

	/// 弹出「最近查询」菜单（动态项；用 TPM::RETURNCMD 拿回选中 ID）。
	fn show_history_menu(&self) {
		let history = self.state.borrow().history.items().to_vec();
		if history.is_empty() {
			self.set_status("暂无搜索历史");
			return;
		}
		let Ok(mut menu) = w::HMENU::CreatePopupMenu() else {
			return;
		};
		for (i, q) in history.iter().enumerate() {
			let label = if q.chars().count() > 60 {
				format!("{}…", q.chars().take(60).collect::<String>())
			} else {
				q.clone()
			};
			let _ = menu.AppendMenu(
				co::MF::STRING,
				w::IdMenu::Id(MENU_HISTORY_BASE + i as u16),
				w::BmpPtrStr::Str(w::WString::from_str(label.replace('&', "&&"))),
			);
		}
		let _ = menu.AppendMenu(co::MF::SEPARATOR, w::IdMenu::None, w::BmpPtrStr::None);
		let _ = menu.AppendMenu(
			co::MF::STRING,
			w::IdMenu::Id(MENU_HISTORY_CLEAR),
			w::BmpPtrStr::Str(w::WString::from_str("清除历史")),
		);
		if let Ok(rc) = self.txt_query.hwnd().GetWindowRect()
			&& let Ok(Some(cmd)) = menu.TrackPopupMenu(
				co::TPM::RETURNCMD | co::TPM::LEFTBUTTON,
				w::POINT { x: rc.left, y: rc.bottom },
				self.wnd.hwnd(),
			)
		{
			if cmd == MENU_HISTORY_CLEAR as i32 {
				{
					let mut st = self.state.borrow_mut();
					st.history.clear();
					let _ = st.history.save();
				}
				self.set_status("搜索历史已清除");
			} else if cmd >= MENU_HISTORY_BASE as i32 {
				let idx = (cmd - MENU_HISTORY_BASE as i32) as usize;
				if let Some(q) = history.get(idx) {
					let _ = self.txt_query.set_text(q);
					self.focus_query(true);
					self.trigger_search_now();
				}
			}
		}
		let _ = menu.DestroyMenu();
	}

	fn show_context_menu(&self, pt: w::POINT) {
		let Ok(mut menu) = w::HMENU::CreatePopupMenu() else {
			return;
		};
		let items: [(u16, &str); 6] = [
			(menu::CMD_OPEN, "打开\tEnter"),
			(menu::CMD_REVEAL, "在资源管理器中定位\tCtrl+Enter"),
			(menu::CMD_DU_ANALYZE, "分析此目录占用"),
			(menu::CMD_COPY_PATH, "复制完整路径\tCtrl+C"),
			(menu::CMD_COPY_NAME, "复制文件名"),
			(menu::CMD_COPY_DIR, "复制所在目录"),
		];
		for (i, (id, label)) in items.iter().enumerate() {
			if i == 2 {
				let _ = menu.AppendMenu(co::MF::SEPARATOR, w::IdMenu::None, w::BmpPtrStr::None);
			}
			let _ = menu.AppendMenu(
				co::MF::STRING,
				w::IdMenu::Id(*id),
				w::BmpPtrStr::Str(w::WString::from_str(label)),
			);
		}
		let _ = menu.track_popup_menu_at_point(pt, self.wnd.hwnd(), self.list.hwnd());
		let _ = menu.DestroyMenu();
	}

	fn on_column_click(&self, index: usize) {
		if matches!(self.state.borrow().mode, Mode::Du { .. }) {
			return;
		}
		let Some(key) = sort_from_column(index) else {
			return;
		};
		{
			let mut st = self.state.borrow_mut();
			st.search.cycle_sort(key);
		}
		self.update_sort_arrow();
		self.trigger_search_now();
	}

	/// 在表头显示当前排序方向（缺它用户不知道按什么排、是升还是降）。
	fn update_sort_arrow(&self) {
		let (sort, desc) = self.state.borrow().search.sort();
		let active = match sort {
			_ if matches!(self.state.borrow().mode, Mode::Du { .. }) => None,
			SortKey::Name => Some(0usize),
			SortKey::Path => Some(1),
			SortKey::Size => Some(2),
			SortKey::Mtime => Some(3),
			_ => None,
		};
		let Some(header) = self.list.header() else {
			return;
		};
		let Ok(items) = header.items().iter() else {
			return;
		};
		for (i, item) in items.enumerate() {
			let arrow = if Some(i) == active {
				if desc {
					gui::HeaderArrow::Desc
				} else {
					gui::HeaderArrow::Asc
				}
			} else {
				gui::HeaderArrow::None
			};
			let _ = item.set_arrow(arrow);
		}
		self.update_header_labels();
	}

	fn update_header_labels(&self) {
		let titles = match &self.state.borrow().mode {
			Mode::Search => SEARCH_TITLES,
			Mode::Du { .. } => ["名称", "路径", "大小", "文件数", "占用"],
		};
		let (sort, desc) = self.state.borrow().search.sort();
		let active = match sort {
			SortKey::Name => Some(0),
			SortKey::Path => Some(1),
			SortKey::Size => Some(2),
			SortKey::Mtime => Some(3),
			_ => None,
		};
		for (index, label) in self.header_labels.iter().enumerate() {
			let mut text = titles[index].to_string();
			if matches!(self.state.borrow().mode, Mode::Search) && active == Some(index) {
				text.push_str(if desc { "  ↓" } else { "  ↑" });
			}
			let _ = label.hwnd().SetWindowText(&text);
		}
	}

	// ---------------- 索引状态 ----------------

	fn refresh_index_info(&self) {
		let tx = self.tx.clone();
		let client = self.client.clone();
		let hwnd_raw = self.wnd.hwnd().ptr() as isize;
		self.wnd.spawn_thread(move || {
			let line = match client.stats() {
				Ok(s) => {
					let mut out = format!(
						"索引 {} 条 · {} MB",
						format::human_count(s.entries),
						format::human_count(s.dump_mb),
					);
					if let Ok(f) = client.feed() {
						out.push_str(&format!(
							" · 实时 +{}{}",
							format::human_count(f.delta_entries),
							if f.saturated { " · 已饱和" } else { "" },
						));
					}
					if client.addr() != "127.0.0.1:19876" {
						out.push_str(&format!(" · {}", client.addr()));
					}
					out
				}
				Err(_) => format!("serve 未连接（{}）", client.addr()),
			};
			let _ = tx.send(TaskMsg::IndexInfo(line));
			wake_pump(hwnd_raw);
			Ok(())
		});
	}
}
