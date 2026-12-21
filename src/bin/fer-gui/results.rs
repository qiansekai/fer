//! 虚拟列表按需读取当前页。服务端已经排好序，行号就是当前页里的下标。

use std::borrow::Cow;
use std::path::Path;

use winsafe::{self as w, co};

use crate::ferapi::{DuNode, Hit};
use crate::format;

pub enum Row {
	Search(Hit),
	Usage(DuNode),
}

impl Row {
	pub fn path(&self) -> &str {
		match self {
			Self::Search(hit) => &hit.path,
			Self::Usage(node) => &node.path,
		}
	}

	pub fn is_dir(&self) -> bool {
		match self {
			Self::Search(hit) => hit.is_dir,
			Self::Usage(_) => true,
		}
	}

	pub fn extension(&self) -> &str {
		Path::new(self.path()).extension().and_then(|s| s.to_str()).unwrap_or_default()
	}

	fn cell(&self, column: i32) -> Cow<'_, str> {
		use Cow::{Borrowed, Owned};
		match (column, self) {
			(0, _) => Borrowed(format::file_name(self.path())),
			(1, Self::Search(hit)) => Owned(format::parent_of(&hit.path).unwrap_or_default()),
			(1, Self::Usage(node)) => Borrowed(&node.path),
			(2, Self::Search(hit)) if hit.is_dir => Borrowed(""),
			(2, Self::Search(hit)) => Owned(format::human_size(hit.size)),
			(2, Self::Usage(node)) => Owned(format::human_size(node.size)),
			(3, Self::Search(hit)) => Owned(format::format_time(hit.mtime)),
			(3, Self::Usage(node)) => Owned(format::human_count(node.files)),
			(4, Self::Usage(node)) => Owned(format::human_size(node.allocated)),
			(4, Self::Search(hit)) if hit.is_dir => Borrowed("文件夹"),
			(4, _) => Owned(self.extension().to_ascii_uppercase()),
			_ => Borrowed(""),
		}
	}

	/// 只在 LVN_GETDISPINFO 的同步回调内写入控件提供的字符缓冲。
	pub fn display(&self, item: &mut w::LVITEM, icon: impl FnOnce() -> i32) {
		if item.mask.has(co::LVIF::IMAGE) {
			item.iImage = if item.iSubItem == 0 { icon() } else { -2 };
		}
		if !item.mask.has(co::LVIF::TEXT) {
			return;
		}
		let (ptr, capacity) = item.raw_pszText();
		if ptr.is_null() || ptr as isize == -1 || capacity <= 0 {
			return;
		}
		// SAFETY: pszText 由 ListView 持有，可写 cchTextMax 个 UTF-16 单元，含结尾 NUL。
		let buf = unsafe { std::slice::from_raw_parts_mut(ptr, capacity as usize) };
		write_text(buf, &self.cell(item.iSubItem));
	}
}

fn write_text(buf: &mut [u16], text: &str) {
	let Some((_, body)) = buf.split_last_mut() else { return };
	let mut len = 0;
	for (dst, unit) in body.iter_mut().zip(text.encode_utf16()) {
		*dst = unit;
		len += 1;
	}
	// 缓冲区刚好截在代理对之间时，舍弃最后一个高代理项。
	if len > 0 && (0xd800..=0xdbff).contains(&buf[len - 1]) {
		len -= 1;
	}
	buf[len] = 0;
}

/// 虚拟列表的键入定位。搜索列表里现有的名称，遵守原生起点和回绕标志。
pub fn find(rows: &[Row], request: &w::NMLVFINDITEM) -> Option<u32> {
	let flags = request.lvfi.flags;
	if !flags.has(co::LVFI::STRING) {
		return None;
	}
	let needle = request.lvfi.psz()?.to_lowercase();
	let start = (request.iStart.max(0) as usize).min(rows.len());
	let wrap = if flags.has(co::LVFI::WRAP) { start } else { 0 };
	(start..rows.len()).chain(0..wrap).find(|&i| {
		let name = format::file_name(rows[i].path()).to_lowercase();
		if flags.has(co::LVFI::PARTIAL) {
			name.starts_with(&needle)
		} else {
			name == needle
		}
	}).map(|i| i as u32)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn list_text_fits_utf16_and_reserves_the_terminator() {
		let mut buf = [1; 4];
		write_text(&mut buf, "文𠀀件");
		assert_eq!(&String::from_utf16(&buf[..3]).unwrap(), "文𠀀");
		assert_eq!(buf[3], 0);
		write_text(&mut buf[..3], "文𠀀件");
		assert_eq!(&buf[..2], &['文' as u16, 0]);
		write_text(&mut buf[..1], "文件");
		assert_eq!(buf[0], 0);
		write_text(&mut [], "文件");
	}
}
