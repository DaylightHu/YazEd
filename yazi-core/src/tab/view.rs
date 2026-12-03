use std::{borrow::Cow, fs::Metadata, io::{self, Read}, ops::{Range, RangeInclusive}, time::SystemTime};

use ratatui_core::{buffer::CellWidth, layout::{Position, Rect}, style::Style};
use ropey::{Rope, RopeSlice};
use unicode_segmentation::{GraphemeCursor, GraphemeIncomplete};
use yazi_macro::impl_data_any;
use yazi_scheduler::NotifyProxy;
use yazi_shared::{scope::Scope, url::{UrlBuf, UrlLike}};

use super::{search::{Search, SearchHit}, syntax::Syntax};

mod assist;
mod outline;
pub use assist::*;
pub use outline::*;

#[derive(Clone, Debug)]
pub struct View {
	pub url:     UrlBuf,
	pub focused: bool,
	pub insert:  bool,
	pub saving:  bool,
	pub stamp:   Option<FileStamp>,
	pub assist:  Option<Box<ViewAssist>>,
	assist_revision: u64,
	count:           Option<usize>,

	text:    Rope,
	bom:     bool,
	crlf:    bool,
	cursor:  usize,
	column:  usize,
	goal:    Option<usize>,
	top:     usize,
	left:    usize,
	search:  Option<Box<Search>>,
	syntax:  Option<Box<Syntax>>,
	outline: Option<Box<ViewOutline>>,
	visual:  Option<ViewSelection>,
	undo:    Vec<Change>,
	joining: bool,
	version: usize,
	saved:   usize,
	next:    usize,
}

#[derive(Clone, Copy, Debug)]
struct ViewSelection {
	anchor:   usize,
	linewise: bool,
	indent:   Option<usize>,
}

pub enum ViewSelectionSpan {
	Bytes(Range<usize>),
	Lines(RangeInclusive<usize>),
}

pub enum ViewSelectionOp {
	Yank,
	Delete,
	Change,
}

#[derive(Clone, Copy)]
pub enum WordMotion {
	NextStart,
	PreviousStart,
	NextEnd,
}

pub struct ViewRegister {
	text:     String,
	linewise: bool,
	crlf:     bool,
}

#[derive(Clone, Debug)]
struct Change {
	cursor:  usize,
	version: usize,
	edits:   Vec<Edit>,
}

#[derive(Clone, Debug)]
struct Edit {
	start:    usize,
	inserted: usize,
	removed:  String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileStamp {
	len:      u64,
	modified: SystemTime,
	#[cfg(unix)]
	identity: (u64, u64, i64, i64),
}

impl FileStamp {
	pub fn new(meta: &Metadata) -> io::Result<Self> {
		#[cfg(unix)]
		use std::os::unix::fs::MetadataExt;

		Ok(Self {
			len:                   meta.len(),
			modified:              meta.modified()?,
			#[cfg(unix)]
			identity:              (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
		})
	}
}

impl_data_any!(View);

impl View {
	pub fn read(url: UrlBuf, reader: impl Read, scope: &Scope) -> io::Result<Self> {
		let mut text = Rope::from_reader(TextReader { reader, scope })?;
		let bom = text.get_char(0) == Some('\u{feff}');
		if bom {
			text.remove(..1);
		}

		let first = text.line(0);
		let crlf = first.len_chars() >= 2
			&& first.char(first.len_chars() - 1) == '\n'
			&& first.char(first.len_chars() - 2) == '\r';
		let syntax = url.as_local().and_then(|path| Syntax::detect(path, first));
		Ok(Self {
			url,
			focused: true,
			insert: false,
			saving: false,
			stamp: None,
			assist: None,
			assist_revision: 0,
			count: None,
			text,
			bom,
			crlf,
			cursor: 0,
			column: 0,
			goal: None,
			top: 0,
			left: 0,
			search: None,
			syntax,
			outline: None,
			visual: None,
			undo: Vec::new(),
			joining: false,
			version: 0,
			saved: 0,
			next: 0,
		})
	}

	pub fn dirty(&self) -> bool { self.version != self.saved }

	pub fn protect(&self) -> bool {
		if self.saving {
			NotifyProxy::push_warn("Saving text", "Wait for the save to finish.");
		} else if self.dirty() {
			NotifyProxy::push_warn(
				"Unsaved changes",
				format!("{}: save with :w or discard with :q!.", self.url.display()),
			);
		} else {
			return false;
		}
		true
	}

	pub fn end_change(&mut self) { self.joining = false; }

	pub fn snapshot(&mut self) -> (Rope, bool) {
		self.end_change();
		self.saving = true;
		(self.text.clone(), self.bom)
	}

	pub fn mark_saved(&mut self, stamp: Option<FileStamp>) {
		self.stamp = stamp;
		self.saved = self.version;
	}

	pub fn newline(&self) -> &'static str { if self.crlf { "\r\n" } else { "\n" } }

	pub fn pending_count(&self) -> Option<usize> { self.count }

	pub fn push_count(&mut self, digit: usize) {
		self.count = Some(
			self.count.unwrap_or_default().saturating_mul(10).saturating_add(digit).min(999_999),
		);
	}

	pub fn take_count(&mut self) -> usize { self.count.take().unwrap_or(1) }

	pub fn clear_count(&mut self) -> bool { self.count.take().is_some() }

	pub fn enter_insert(&mut self, after: bool) {
		self.count = None;
		if after {
			let line = self.cursor_line();
			let end = self.text.line_to_char(line) + self.line(line).len_chars();
			if self.cursor < end {
				self.horizontal(false);
			}
		}
		self.insert = true;
	}

	pub fn paste(&mut self, text: &str) -> bool {
		let mut clean = String::with_capacity(text.len());
		let mut chars = text.chars().peekable();
		while let Some(c) = chars.next() {
			match c {
				'\r' | '\n' => {
					if c == '\r' && chars.peek() == Some(&'\n') {
						chars.next();
					}
					clean.push_str(self.newline());
				}
				_ if c == '\t' || !c.is_control() => clean.push(c),
				_ => {}
			}
		}
		self.type_text(&clean)
	}

	pub fn type_text(&mut self, text: &str) -> bool {
		if text.is_empty() {
			return false;
		}
		self.replace(self.cursor..self.cursor, text);
		true
	}

	pub fn type_delimiter(&mut self, key: char) -> bool {
		let Some((open, close)) = delimiter_pair(key) else {
			return false;
		};
		if open == close {
			if self.is_escaped(self.cursor) {
				let mut bytes = [0; 4];
				return self.type_text(key.encode_utf8(&mut bytes));
			}
			if self.skip_closer(key) {
				return true;
			}
			let previous = self.cursor.checked_sub(1).and_then(|pos| self.text.get_char(pos));
			if key == '\'' && previous.is_some_and(|c| c.is_alphanumeric() || c == '_') {
				return self.type_text("'");
			}
		} else if key == close {
			return self.type_closer(close);
		}

		let cursor = self.cursor;
		let pair: String = [open, close].into_iter().collect();
		self.replace(cursor..cursor, &pair);
		self.set_cursor(cursor + 1);
		true
	}

	fn is_escaped(&self, cursor: usize) -> bool {
		self.text.chars_at(cursor).reversed().take_while(|&c| c == '\\').count() % 2 != 0
	}

	fn skip_closer(&mut self, closer: char) -> bool {
		if self.text.get_char(self.cursor) != Some(closer) {
			return false;
		}
		self.set_cursor(self.adjacent(false));
		true
	}

	pub fn insert_newline(&mut self) -> bool {
		let row = self.cursor_line();
		let start = self.text.line_to_char(row);
		let before = self.text.slice(start..self.cursor).to_string();
		let indent = self.current_indent();
		let (tabs, width) = self.indent_style();
		let opener = before.trim_end().chars().next_back();
		let closer = self.text.get_char(self.cursor);
		let split_pair = matches!(
			(opener, closer),
			(Some('{'), Some('}')) | (Some('['), Some(']')) | (Some('('), Some(')'))
		);
		let increase = matches!(opener, Some('{' | '[' | '('));
		let mut first = String::from(self.newline());
		first.push_str(&indent);
		if increase {
			if tabs {
				first.push('\t');
			} else {
				first.extend(std::iter::repeat_n(' ', width));
			}
		}
		let cursor = self.cursor + first.chars().count();
		let mut inserted = first;
		if split_pair {
			inserted.push_str(self.newline());
			inserted.push_str(&indent);
		}
		self.replace(self.cursor..self.cursor, &inserted);
		if split_pair {
			self.set_cursor(cursor);
		}
		true
	}

	pub fn insert_indent(&mut self) -> bool {
		let (tabs, width) = self.indent_style();
		if tabs {
			self.type_text("\t")
		} else if width == 2 {
			self.type_text("  ")
		} else {
			self.type_text("    ")
		}
	}

	pub fn smart_backspace(&mut self) -> bool {
		if self.cursor > 0 {
			let before = self.text.get_char(self.cursor - 1);
			let after = self.text.get_char(self.cursor);
			if let Some((open, close)) = before.and_then(delimiter_pair)
				&& before == Some(open)
				&& after == Some(close)
				&& (open != close || !self.is_escaped(self.cursor - 1))
			{
				self.replace(self.cursor - 1..self.cursor + 1, "");
				return true;
			}
		}
		let row = self.cursor_line();
		let start = self.text.line_to_char(row);
		let prefix = self.text.slice(start..self.cursor);
		if prefix.len_chars() > 0 && prefix.chars().all(|c| matches!(c, ' ' | '\t')) {
			let remove = if prefix.char(prefix.len_chars() - 1) == '\t' {
				1
			} else {
				let (_, width) = self.indent_style();
				let spaces = prefix.to_string().bytes().rev().take_while(|b| *b == b' ').count();
				(spaces.saturating_sub(1) % width) + 1
			};
			self.replace(self.cursor - remove..self.cursor, "");
			return true;
		}
		self.delete(true)
	}

	fn type_closer(&mut self, closer: char) -> bool {
		if self.skip_closer(closer) {
			return true;
		}
		let row = self.cursor_line();
		let start = self.text.line_to_char(row);
		let prefix = self.text.slice(start..self.cursor);
		if prefix.len_chars() > 0 && prefix.chars().all(|c| matches!(c, ' ' | '\t')) {
			let remove = if prefix.char(prefix.len_chars() - 1) == '\t' {
				1
			} else {
				let (_, width) = self.indent_style();
				prefix.to_string().bytes().rev().take_while(|b| *b == b' ').count().min(width)
			};
			self.replace(self.cursor - remove..self.cursor, "");
		}
		let mut bytes = [0; 4];
		self.type_text(closer.encode_utf8(&mut bytes))
	}

	fn current_indent(&self) -> String {
		self.line(self.cursor_line()).chars().take_while(|c| matches!(c, ' ' | '\t')).collect()
	}

	pub fn indent_guide_width(&self, rows: Range<usize>) -> usize {
		let mut min_spaces = usize::MAX;
		for row in rows {
			let mut spaces = 0;
			for c in self.line(row).chars() {
				match c {
					'\t' => return 4,
					' ' => spaces += 1,
					_ => break,
				}
			}
			if spaces > 0 {
				min_spaces = min_spaces.min(spaces);
			}
		}
		if min_spaces == 2 { 2 } else { 4 }
	}

	pub fn indent_guides(&self, rows: Range<usize>) -> Vec<Vec<usize>> {
		if rows.is_empty() {
			return Vec::new();
		}

		// Like ibl.nvim's viewport buffer, a small amount of context is enough to
		// distinguish structural indentation from alignment on continuation lines.
		let context_start = rows.start.saturating_sub(32);
		let context_end = rows.end.saturating_add(32).min(self.line_count());
		let width = self.indent_guide_width(context_start..context_end);
		let mut state = IndentGuideState::default();
		let mut result = Vec::with_capacity(rows.len());

		for row in context_start..rows.end {
			let (indent, whitespace_only, has_tab) = self.line_indent(row);
			let guides = state.guides(indent, width, whitespace_only, has_tab);
			if row >= rows.start {
				result.push(guides);
			}
		}
		result
	}

	fn line_indent(&self, row: usize) -> (usize, bool, bool) {
		let mut columns = 0;
		let mut has_tab = false;
		for c in self.line(row).chars() {
			match c {
				' ' => columns += 1,
				'\t' => {
					has_tab = true;
					columns += 4 - columns % 4;
				}
				'\r' | '\n' => return (columns, true, has_tab),
				_ => return (columns, false, has_tab),
			}
		}
		(columns, true, has_tab)
	}

	fn indent_style(&self) -> (bool, usize) {
		let row = self.cursor_line();
		let mut min_spaces = usize::MAX;
		for row in row.saturating_sub(99)..=row {
			let line = self.line(row);
			let mut spaces = 0;
			for c in line.chars() {
				match c {
					'\t' => return (true, 1),
					' ' => spaces += 1,
					_ => break,
				}
			}
			if spaces > 0 {
				min_spaces = min_spaces.min(spaces);
			}
		}
		(false, if min_spaces == 2 { 2 } else { 4 })
	}

	pub fn delete(&mut self, backward: bool) -> bool {
		let other = self.adjacent(backward);
		if other == self.cursor {
			return false;
		}
		self.replace(other.min(self.cursor)..other.max(self.cursor), "");
		true
	}

	pub fn visual_mode(&self) -> Option<bool> { self.visual.map(|v| v.linewise) }

	pub fn toggle_visual(&mut self, linewise: bool) {
		self.end_change();
		self.clear_search_match();
		self.visual = match self.visual {
			Some(v) if v.linewise == linewise => None,
			Some(v) => Some(ViewSelection { linewise, ..v }),
			None => Some(ViewSelection { anchor: self.cursor, linewise, indent: None }),
		};
	}

	pub fn cancel_visual(&mut self) -> bool { self.visual.take().is_some() }

	pub fn swap_visual_end(&mut self) -> bool {
		let Some(visual) = &mut self.visual else { return false };
		std::mem::swap(&mut self.cursor, &mut visual.anchor);
		self.goal = None;
		self.update_column();
		true
	}

	pub fn indent_visual(&mut self, unindent: bool) -> bool {
		let Some(visual) = self.visual.filter(|v| v.linewise) else { return false };
		let anchor_row = self.text.char_to_line(visual.anchor);
		let cursor_row = self.cursor_line();
		let first = anchor_row.min(cursor_row);
		let last = anchor_row.max(cursor_row);
		let anchor_offset = visual.anchor - self.text.line_to_char(anchor_row);
		let cursor_offset = self.cursor - self.text.line_to_char(cursor_row);
		let indent = visual.indent.unwrap_or_else(|| self.visual_indent_style(first, last));
		let (unit, width) = match indent {
			0 => ("\t", 4),
			2 => ("  ", 2),
			_ => ("    ", 4),
		};
		let mut removed = Vec::with_capacity(last - first + 1);
		let mut replacement = String::new();

		for row in first..=last {
			let start = self.text.line_to_char(row);
			let end = self.text.line_to_char(row + 1);
			let line = self.text.slice(start..end).to_string();
			if unindent {
				let count = if line.starts_with('\t') {
					1
				} else {
					line.as_bytes().iter().take(width).take_while(|b| **b == b' ').count()
				};
				removed.push(count);
				replacement.push_str(&line[count..]);
			} else {
				removed.push(0);
				replacement.push_str(unit);
				replacement.push_str(&line);
			}
		}

		if unindent && removed.iter().all(|count| *count == 0) {
			return false;
		}
		let range = self.text.line_to_char(first)..self.text.line_to_char(last + 1);
		self.end_change();
		self.replace(range, &replacement);

		let offset = |row: usize, old: usize, view: &Self| {
			let changed = removed[row - first];
			let new = if unindent { old.saturating_sub(changed) } else { old + unit.len() };
			new.min(view.line(row).len_chars())
		};
		let anchor = self.text.line_to_char(anchor_row) + offset(anchor_row, anchor_offset, self);
		let cursor = self.text.line_to_char(cursor_row) + offset(cursor_row, cursor_offset, self);
		self.visual = Some(ViewSelection { anchor, linewise: true, indent: Some(indent) });
		self.set_cursor(cursor);
		true
	}

	fn visual_indent_style(&self, first: usize, last: usize) -> usize {
		let mut min_spaces = usize::MAX;
		for row in first.saturating_sub(99)..=last {
			let mut spaces = 0;
			for c in self.line(row).chars() {
				match c {
					'\t' => return 0,
					' ' => spaces += 1,
					_ => break,
				}
			}
			if spaces > 0 {
				min_spaces = min_spaces.min(spaces);
			}
		}
		if min_spaces == 2 { 2 } else { 4 }
	}

	pub fn visual_span(&self) -> Option<ViewSelectionSpan> {
		let visual = self.visual?;
		let start = visual.anchor.min(self.cursor);
		let end = visual.anchor.max(self.cursor);
		Some(if visual.linewise {
			ViewSelectionSpan::Lines(self.text.char_to_line(start)..=self.text.char_to_line(end))
		} else {
			let end = boundary(self.text.slice(..), self.text.char_to_byte(end), false);
			ViewSelectionSpan::Bytes(self.text.char_to_byte(start)..end)
		})
	}

	pub fn surround_visual(&mut self, key: char) -> bool {
		let Some((open, close)) = delimiter_pair(key) else {
			return false;
		};
		let Some(span) = self.visual_span() else {
			return false;
		};
		let range = match span {
			ViewSelectionSpan::Bytes(bytes) => {
				self.text.byte_to_char(bytes.start)..self.text.byte_to_char(bytes.end)
			}
			ViewSelectionSpan::Lines(lines) => {
				let last = *lines.end();
				// Leave the final line ending outside the delimiters.
				self.text.line_to_char(*lines.start())
					..self.text.line_to_char(last) + self.line(last).len_chars()
			}
		};

		let start = range.start;
		let selected = self.text.slice(range.clone());
		let mut wrapped = String::with_capacity(selected.len_bytes() + 2);
		wrapped.push(open);
		for chunk in selected.chunks() {
			wrapped.push_str(chunk);
		}
		wrapped.push(close);

		self.visual = None;
		self.clear_count();
		self.end_change();
		self.replace(range, &wrapped);
		self.set_cursor(start);
		true
	}

	pub fn finish_visual(&mut self, op: ViewSelectionOp) -> Option<ViewRegister> {
		let span = self.visual_span()?;
		self.visual = None;
		let (mut range, lines) = match span {
			ViewSelectionSpan::Bytes(bytes) => {
				(self.text.byte_to_char(bytes.start)..self.text.byte_to_char(bytes.end), None)
			}
			ViewSelectionSpan::Lines(lines) => (
				self.text.line_to_char(*lines.start())..self.text.line_to_char(lines.end() + 1),
				Some(lines),
			),
		};
		let register = (!range.is_empty() || lines.is_some()).then(|| ViewRegister {
			text:     String::from(self.text.slice(range.clone())),
			linewise: lines.is_some(),
			crlf:     self.crlf,
		});

		match op {
			ViewSelectionOp::Yank => self.set_cursor(range.start),
			ViewSelectionOp::Delete => {
				// The final unterminated line has its separator before it.
				if let Some(lines) = lines
					&& *lines.end() == self.line_count() - 1
					&& *lines.start() > 0
				{
					let previous = lines.start() - 1;
					range.start = self.text.line_to_char(previous) + self.line(previous).len_chars();
				}
				if !range.is_empty() {
					self.replace(range, "");
				}
			}
			ViewSelectionOp::Change => {
				self.insert = true;
				let start = range.start;
				let line_break = lines.is_some_and(|rows| *rows.end() + 1 < self.line_count());
				if line_break {
					self.replace(range, self.newline());
					self.set_cursor(start);
				} else if !range.is_empty() {
					self.replace(range, "");
				}
			}
		}
		register
	}

	pub fn put_register(&mut self, register: &ViewRegister, before: bool) -> bool {
		let mut text = Cow::Borrowed(register.text.as_str());
		if register.crlf != self.crlf && text.contains('\n') {
			text = if self.crlf {
				Cow::Owned(text.replace("\r\n", "\n").replace('\n', "\r\n"))
			} else {
				Cow::Owned(text.replace("\r\n", "\n"))
			};
		}

		let line = self.cursor_line();
		let (at, first_line) = if !register.linewise {
			let end = self.text.line_to_char(line) + self.line(line).len_chars();
			(if before { self.cursor } else { self.adjacent(false).min(end) }, None)
		} else if self.text.len_chars() == 0 {
			if text.is_empty() {
				text = Cow::Borrowed(self.newline());
			}
			(0, Some(0))
		} else if before || line + 1 < self.line_count() {
			if !text.ends_with('\n') {
				text.to_mut().push_str(self.newline());
			}
			let start = self.text.line_to_char(line + usize::from(!before));
			(start, Some(start))
		} else {
			let last = text.strip_suffix("\r\n").or_else(|| text.strip_suffix('\n')).unwrap_or(&text);
			text = Cow::Owned(format!("{}{last}", self.newline()));
			let start = self.text.len_chars();
			(start, Some(start + self.newline().chars().count()))
		};
		if text.is_empty() {
			return false;
		}

		self.end_change();
		self.replace(at..at, &text);
		if let Some(start) = first_line {
			self.set_cursor(start);
		} else {
			self.horizontal(true);
		}
		true
	}

	fn replace(&mut self, range: Range<usize>, text: &str) {
		self.outline = None;
		self.assist_revision += 1;
		if !self.joining {
			self.undo.push(Change { cursor: self.cursor, version: self.version, edits: Vec::new() });
			self.next += 1;
			self.version = self.next;
			self.joining = self.insert;
		}

		let start = range.start;
		let removed =
			if range.is_empty() { String::new() } else { String::from(self.text.slice(range.clone())) };
		let inserted = text.chars().count();
		self.invalidate_syntax(range.clone(), text);
		self.text.remove(range);
		self.text.insert(start, text);

		let edits = &mut self.undo.last_mut().unwrap().edits;
		if let Some(last) = edits.last_mut()
			&& last.start + last.inserted == start
			&& removed.is_empty()
		{
			last.inserted += inserted;
		} else {
			edits.push(Edit { start, inserted, removed });
		}

		let offset = self.text.char_to_byte(start + inserted);
		// Inserting or removing text can join the graphemes on either side of the edit.
		let slice = self.text.slice(..);
		let before = boundary(slice, offset, true);
		let after = boundary(slice, before, false);
		self.cursor = slice.byte_to_char(if offset == 0 { 0 } else { after });
		self.goal = None;
		self.update_column();
	}

	pub fn undo(&mut self) -> bool {
		self.end_change();
		let Some(change) = self.undo.pop() else { return false };
		self.outline = None;
		self.assist_revision += 1;
		for edit in change.edits.into_iter().rev() {
			let range = edit.start..edit.start + edit.inserted;
			self.invalidate_syntax(range.clone(), &edit.removed);
			self.text.remove(range);
			self.text.insert(edit.start, &edit.removed);
		}
		self.cursor = change.cursor;
		self.version = change.version;
		self.goal = None;
		self.update_column();
		true
	}

	fn adjacent(&self, backward: bool) -> usize {
		let slice = self.text.slice(..);
		let offset = boundary(slice, slice.char_to_byte(self.cursor), backward);
		slice.byte_to_char(offset)
	}

	pub fn horizontal(&mut self, backward: bool) {
		self.end_change();
		self.cursor = self.adjacent(backward);
		self.goal = None;
		self.update_column();
	}

	pub fn horizontal_count(&mut self, backward: bool, count: usize) {
		for _ in 0..count {
			let before = self.cursor;
			self.horizontal(backward);
			if self.cursor == before {
				break;
			}
		}
	}

	pub fn move_word(&mut self, motion: WordMotion, count: usize) {
		self.end_change();
		self.set_cursor(word_destination(self.text.slice(..), self.cursor, motion, count));
	}

	pub fn line_edge(&mut self, end: bool) {
		self.end_change();
		let line = self.cursor_line();
		let start = self.text.line_to_char(line);
		self.cursor = if end { start + self.line(line).len_chars() } else { start };
		self.goal = None;
		self.update_column();
	}

	pub fn vertical(&mut self, delta: isize) {
		let line = self.cursor_line().saturating_add_signed(delta).min(self.line_count() - 1);
		self.move_to_line(line);
	}

	pub fn move_to_line(&mut self, line: usize) {
		self.end_change();
		let goal = *self.goal.get_or_insert(self.column);
		let mut offset = 0;
		let mut column = 0;
		for grapheme in graphemes(self.line(line)) {
			let next = column + cell_width(grapheme, column);
			if next > goal {
				break;
			}
			column = next;
			offset += grapheme.len_chars();
		}
		self.cursor = self.text.line_to_char(line) + offset;
		self.column = column;
		self.clear_search_match();
	}

	pub fn cursor_line(&self) -> usize { self.text.char_to_line(self.cursor) }

	fn set_cursor(&mut self, cursor: usize) {
		self.cursor = cursor;
		self.goal = None;
		self.update_column();
	}

	fn update_column(&mut self) {
		self.clear_search_match();
		let start = self.text.line_to_char(self.cursor_line());
		let prefix = self.text.slice(start..self.cursor);
		self.column = graphemes(prefix).fold(0, |col, g| col + cell_width(g, col));
	}

	pub fn start_search(&mut self, query: String, backward: bool) -> bool {
		self.search = Search::new(query, backward).map(Box::new);
		self.find(backward, false).unwrap_or(false)
	}

	pub fn repeat_search(&mut self, reverse: bool) -> Option<bool> {
		self.find(self.search.as_ref()?.backward ^ reverse, true)
	}

	/// Return the UTF-8 byte offsets of the bracket at the cursor and its match.
	///
	/// The character immediately before the cursor is also considered so that a
	/// pair is highlighted as soon as its opening or closing bracket is typed.
	pub fn matching_bracket_bytes(&self, limit: usize) -> Option<(usize, usize)> {
		let (at, mate) = self.matching_bracket(limit)?;
		Some((self.text.char_to_byte(at), self.text.char_to_byte(mate)))
	}

	pub fn jump_matching_bracket(&mut self) -> bool {
		let Some((_, mate)) = self.matching_bracket(usize::MAX) else { return false };
		self.end_change();
		self.set_cursor(mate);
		true
	}

	fn matching_bracket(&self, limit: usize) -> Option<(usize, usize)> {
		let len = self.text.len_chars();
		let candidate = |index: usize| -> Option<(usize, char)> {
			(index < len)
				.then(|| (index, self.text.char(index)))
				.filter(|(_, c)| matches!(c, '(' | ')' | '[' | ']' | '{' | '}'))
		};
		let (at, bracket) = candidate(self.cursor)
			.or_else(|| self.cursor.checked_sub(1).and_then(candidate))?;
		let (open, close, forward) = match bracket {
			'(' => ('(', ')', true),
			'[' => ('[', ']', true),
			'{' => ('{', '}', true),
			')' => ('(', ')', false),
			']' => ('[', ']', false),
			'}' => ('{', '}', false),
			_ => return None,
		};

		let mate = if forward {
			let mut depth = 0usize;
			let end = at.saturating_add(limit).saturating_add(1).min(len);
			let mut found = None;
			for index in at..end {
				let c = self.text.char(index);
				if c == open {
					depth += 1;
				} else if c == close {
					depth -= 1;
					if depth == 0 {
						found = Some(index);
						break;
					}
				}
			}
			found?
		} else {
			let mut depth = 0usize;
			let start = at.saturating_sub(limit);
			let mut found = None;
			for index in (start..=at).rev() {
				let c = self.text.char(index);
				if c == close {
					depth += 1;
				} else if c == open {
					depth -= 1;
					if depth == 0 {
						found = Some(index);
						break;
					}
				}
			}
			found?
		};
		Some((at, mate))
	}

	fn find(&mut self, backward: bool, repeat: bool) -> Option<bool> {
		let search = self.search.as_ref()?;
		let from = search
			.hit
			.as_ref()
			.map_or_else(|| self.text.char_to_byte(self.cursor), |hit| hit.bytes.start);
		let from = (from + usize::from(repeat && !backward)).min(self.text.len_bytes());
		let Some(bytes) = search.find(&self.text, from, backward) else {
			return Some(false);
		};

		let slice = self.text.slice(..);
		// The query can start or end inside a grapheme, but the cursor and highlight use whole graphemes.
		let (start, _) = grapheme_bounds(slice, bytes.start);
		let (_, end) = grapheme_bounds(slice, bytes.end);
		self.end_change();
		self.cursor = self.text.byte_to_char(start);
		self.goal = None;
		self.update_column();

		let line = self.cursor_line();
		let end_column = graphemes(self.text.byte_slice(start..end))
			.fold(self.column, |col, g| col + cell_width(g, col));
		self.search.as_mut()?.hit =
			Some(SearchHit { bytes, line, line_start: self.text.line_to_byte(line), end_column });
		Some(true)
	}

	pub fn match_on_line(&self, line: usize) -> Option<Range<usize>> {
		let hit = self.search.as_ref()?.hit.as_ref().filter(|hit| hit.line == line)?;
		Some(hit.bytes.start - hit.line_start..hit.bytes.end - hit.line_start)
	}

	fn clear_search_match(&mut self) {
		if let Some(search) = &mut self.search {
			search.hit = None;
		}
	}

	fn invalidate_syntax(&mut self, range: Range<usize>, inserted: &str) {
		if let Some(syntax) = &mut self.syntax {
			let row = self.text.char_to_line(range.start);
			let lines_shifted =
				row != self.text.char_to_line(range.end) || inserted.as_bytes().contains(&b'\n');
			syntax.invalidate(row, lines_shifted);
		}
	}

	pub fn prepare_syntax(&mut self, rows: Range<usize>, ready: fn()) {
		if let Some(syntax) = &mut self.syntax {
			syntax.prepare(&self.text, rows, ready);
		}
	}

	/// Style runs ending at exclusive UTF-8 byte offsets within the line.
	pub fn syntax_styles(&self, row: usize) -> &[(usize, Style)] {
		self.syntax.as_ref().map_or(&[], |s| s.styles(row))
	}

	pub fn line_count(&self) -> usize { self.text.len_lines() }

	pub fn line_byte(&self, index: usize) -> usize { self.text.line_to_byte(index) }

	pub fn line(&self, index: usize) -> RopeSlice<'_> {
		let line = self.text.line(index);
		let mut end = line.len_chars();
		if end > 0 && line.char(end - 1) == '\n' {
			end -= 1;
			if end > 0 && line.char(end - 1) == '\r' {
				end -= 1;
			}
		}
		line.slice(..end)
	}

	pub fn reveal(&mut self, width: usize, height: usize) {
		(self.top, self.left) = self.viewport(width, height);
	}

	pub fn gutter_width(&self, width: usize) -> usize {
		if width < 3 {
			return 0;
		}
		let digits = self.line_count().max(1).ilog10() as usize + 1;
		(digits + 1).min(width - 1)
	}

	pub fn viewport(&self, width: usize, height: usize) -> (usize, usize) {
		let width = width.saturating_sub(self.gutter_width(width)).max(1);
		let line = self.cursor_line();
		let top = self
			.top
			.clamp(line.saturating_sub(height.saturating_sub(1)), line)
			.min(self.line_count().saturating_sub(height.max(1)));
		let left = if self
			.search
			.as_ref()
			.and_then(|search| search.hit.as_ref())
			.is_some_and(|hit| hit.end_column > self.left.saturating_add(width))
		{
			self.column
		} else {
			self.left.clamp(self.column.saturating_sub(width.saturating_sub(1)), self.column)
		};
		(top, left)
	}

	pub fn screen_cursor(&self, area: Rect) -> Option<Position> {
		if area.width == 0 || area.height < 2 || self.outline().is_some() {
			return None;
		}
		let gutter = self.gutter_width(area.width as usize);
		let (top, left) = self.viewport(area.width as usize, area.height as usize - 1);
		Some(Position {
			x: area.x + gutter as u16 + (self.column - left) as u16,
			y: area.y + (self.cursor_line() - top) as u16,
		})
	}

	pub fn cursor_cells(&self) -> usize {
		let row = self.cursor_line();
		let line = self.line(row);
		let start = self.text.char_to_byte(self.cursor) - self.line_byte(row);
		if start >= line.len_bytes() || line.byte(start) == b'\t' {
			return 1;
		}
		let end = boundary(line, start, false);
		cell_width(line.byte_slice(start..end), self.column).max(1)
	}
}

#[derive(Default)]
struct IndentGuideState {
	cap:   bool,
	seen:  bool,
	stack: Vec<usize>,
}

impl IndentGuideState {
	fn guides(
		&mut self,
		indent: usize,
		width: usize,
		whitespace_only: bool,
		has_tab: bool,
	) -> Vec<usize> {
		if whitespace_only {
			// Do not let an empty separator line erase the surrounding block
			// context; it simply has nothing to draw itself.
			self.cap = false;
			self.seen = true;
			return Vec::new();
		}

		let mut guides = Vec::new();
		let smart_cap = self.seen && !has_tab;
		let indent_cap = if self.cap {
			self.cap = false;
			self.stack.first().copied().unwrap_or(0)
		} else {
			self.stack.last().copied().unwrap_or(0)
		};

		for column in (0..indent).step_by(width) {
			if !smart_cap || self.stack.contains(&column) || column < indent_cap {
				guides.push(column);
			} else {
				// Keep the known block levels, but do not turn argument/string
				// alignment into a forest of extra guides.
				self.cap = true;
			}
		}

		self.stack.retain(|column| *column < indent);
		self.stack.push(indent);
		self.seen = true;
		guides
	}
}

#[cfg(test)]
mod indent_guide_tests {
	use super::IndentGuideState;

	#[test]
	fn follows_structural_indent_levels() {
		let mut state = IndentGuideState::default();
		assert_eq!(state.guides(0, 4, false, false), Vec::<usize>::new());
		assert_eq!(state.guides(4, 4, false, false), vec![0]);
		assert_eq!(state.guides(8, 4, false, false), vec![0, 4]);
	}

	#[test]
	fn caps_repeated_alignment_indent() {
		let mut state = IndentGuideState::default();
		state.guides(0, 4, false, false);
		state.guides(4, 4, false, false);
		assert_eq!(state.guides(20, 4, false, false), vec![0, 4]);
		assert_eq!(state.guides(20, 4, false, false), vec![0, 4]);
	}

	#[test]
	fn hides_guides_on_whitespace_only_lines() {
		let mut state = IndentGuideState::default();
		state.guides(0, 4, false, false);
		assert!(state.guides(12, 4, true, false).is_empty());
	}
}

#[cfg(test)]
mod word_motion_tests {
	use super::{Rope, Scope, View, ViewSelectionSpan, WordMotion::*, word_destination};

	#[test]
	fn moves_by_identifier_and_symbol_runs_across_lines() {
		let text = Rope::from_str("  user_profile::send\r\n\t名字");
		let text = text.slice(..);
		assert_eq!(word_destination(text, 0, NextStart, 1), 2);
		assert_eq!(word_destination(text, 2, NextStart, 1), 14);
		assert_eq!(word_destination(text, 2, NextStart, 3), 23);
		assert_eq!(word_destination(text, 23, PreviousStart, 2), 14);
		assert_eq!(word_destination(text, 14, PreviousStart, 1), 2);
		assert_eq!(word_destination(text, 2, NextEnd, 3), 19);
		assert_eq!(word_destination(text, 19, NextEnd, 1), 24);
	}

	#[test]
	fn keeps_combining_characters_and_emoji_together() {
		let text = Rope::from_str("e\u{301}x 👩‍💻 y");
		let text = text.slice(..);
		assert_eq!(word_destination(text, 0, NextEnd, 1), 2);
		assert_eq!(word_destination(text, 2, NextEnd, 1), 4);
		assert_eq!(word_destination(text, 4, NextEnd, 1), 8);
		assert_eq!(word_destination(text, 8, PreviousStart, 1), 4);
		assert_eq!(word_destination(text, 4, PreviousStart, 1), 0);
		assert_eq!(word_destination(text, 0, NextStart, 999_999), text.len_chars());
	}

	#[test]
	fn counted_motion_extends_the_visual_selection() {
		let mut view = View::read(
			std::path::PathBuf::from("/tmp/word-motion.txt").into(),
			"alpha beta γ".as_bytes(),
			&Scope::default(),
		)
		.unwrap();

		view.toggle_visual(false);
		view.push_count(2);
		let count = view.take_count();
		view.move_word(NextEnd, count);

		assert!(matches!(view.visual_span(), Some(ViewSelectionSpan::Bytes(span)) if span == (0..10)));
		assert!(!view.dirty());
	}
}

#[cfg(test)]
mod delimiter_tests {
	use super::{Scope, View};

	fn view(text: &str) -> View {
		View::read(
			std::path::PathBuf::from("/tmp/delimiters.txt").into(),
			text.as_bytes(),
			&Scope::default(),
		)
		.unwrap()
	}

	#[test]
	fn completes_quotes_skips_the_closer_and_deletes_empty_pairs() {
		for quote in ['\'', '"'] {
			let mut view = view("");
			view.enter_insert(false);
			assert!(view.type_delimiter(quote));
			assert_eq!(view.text.to_string(), format!("{quote}{quote}"));
			assert_eq!(view.cursor, 1);
			assert!(view.smart_backspace());
			assert_eq!(view.text.len_chars(), 0);

			view.type_delimiter(quote);
			view.type_text("lihua");
			assert!(view.type_delimiter(quote));
			assert_eq!(view.text.to_string(), format!("{quote}lihua{quote}"));
			assert_eq!(view.cursor, 7);
		}
	}

	#[test]
	fn types_escaped_quotes_and_apostrophes_literally() {
		let mut escaped = view(r#"\"#);
		escaped.line_edge(true);
		escaped.type_delimiter('"');
		assert_eq!(escaped.text.to_string(), r#"\""#);

		let mut even = view(r"\\");
		even.line_edge(true);
		even.type_delimiter('"');
		assert_eq!(even.text.to_string(), r#"\\"""#);

		let mut apostrophe = view("don");
		apostrophe.line_edge(true);
		apostrophe.type_delimiter('\'');
		apostrophe.type_text("t");
		assert_eq!(apostrophe.text.to_string(), "don't");
	}

	#[test]
	fn surrounds_a_character_selection_and_undoes_it_as_one_change() {
		let mut view = view("mynameislihua");
		view.set_cursor(8);
		view.toggle_visual(false);
		view.horizontal_count(false, 4);

		assert!(view.surround_visual('('));
		assert_eq!(view.text.to_string(), "mynameis(lihua)");
		assert_eq!(view.visual_mode(), None);
		assert_eq!(view.cursor, 8);

		assert!(view.undo());
		assert_eq!(view.text.to_string(), "mynameislihua");
		assert!(!view.dirty());
	}

	#[test]
	fn surrounds_whole_lines_as_one_block_without_taking_the_final_newline() {
		let mut view = view("keep\r\nalpha\r\nβeta\r\nnext\r\n");
		view.move_to_line(2);
		view.toggle_visual(true);
		view.vertical(-1);

		assert!(view.surround_visual(']'));
		assert_eq!(view.text.to_string(), "keep\r\n[alpha\r\nβeta]\r\nnext\r\n");
	}
}

struct TextReader<'a, R> {
	reader: R,
	scope:  &'a Scope,
}

impl<R: Read> Read for TextReader<'_, R> {
	fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
		if self.scope.is_cancelled() {
			return Err(io::ErrorKind::Interrupted.into());
		}
		let len = self.reader.read(buf)?;
		if buf[..len].iter().any(|b| matches!(b, 0..=8 | 11..=12 | 14..=31 | 127)) {
			return Err(io::ErrorKind::InvalidData.into());
		}
		Ok(len)
	}
}

pub fn graphemes(slice: RopeSlice<'_>) -> impl Iterator<Item = RopeSlice<'_>> {
	let mut cursor = GraphemeCursor::new(0, slice.len_bytes(), true);
	std::iter::from_fn(move || {
		let start = cursor.cur_cursor();
		let end = seek_boundary(slice, &mut cursor, false)?;
		Some(slice.byte_slice(start..end))
	})
}

pub fn cell_width(grapheme: RopeSlice<'_>, column: usize) -> usize {
	let text = grapheme_text(grapheme);
	if text == "\t" { 4 - column % 4 } else { text.cell_width() as usize }
}

pub fn grapheme_text(grapheme: RopeSlice<'_>) -> Cow<'_, str> {
	if grapheme.char(0).is_control() && grapheme.char(0) != '\t' {
		Cow::Borrowed("�")
	} else {
		grapheme.into()
	}
}

fn delimiter_pair(key: char) -> Option<(char, char)> {
	Some(match key {
		'(' | ')' => ('(', ')'),
		'[' | ']' => ('[', ']'),
		'{' | '}' => ('{', '}'),
		'\'' | '"' => (key, key),
		_ => return None,
	})
}

fn boundary(slice: RopeSlice<'_>, offset: usize, backward: bool) -> usize {
	let mut cursor = GraphemeCursor::new(offset, slice.len_bytes(), true);
	seek_boundary(slice, &mut cursor, backward).unwrap_or(if backward {
		0
	} else {
		slice.len_bytes()
	})
}

fn grapheme_bounds(slice: RopeSlice<'_>, offset: usize) -> (usize, usize) {
	let previous = boundary(slice, offset, true);
	let next = boundary(slice, previous, false);
	if next > offset && offset > previous { (previous, next) } else { (offset, offset) }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum WordKind {
	Space,
	Word,
	Symbol,
}

fn word_destination(text: RopeSlice<'_>, start: usize, motion: WordMotion, mut count: usize) -> usize {
	if count == 0 {
		return start;
	}

	let len = text.len_bytes();
	let kind_at = |byte| {
		if byte == len {
			return WordKind::Space;
		}
		let (chunk, chunk_start, ..) = text.chunk_at_byte(byte);
		let c = chunk[byte - chunk_start..].chars().next().unwrap();
		if c.is_whitespace() {
			WordKind::Space
		} else if c.is_alphanumeric() || c == '_' {
			WordKind::Word
		} else {
			WordKind::Symbol
		}
	};

	let start = text.char_to_byte(start);
	let backward = matches!(motion, WordMotion::PreviousStart);
	let mut cursor = GraphemeCursor::new(start, len, true);
	let mut position = start;
	let mut kind = kind_at(position);
	let mut last_stop = start;
	while let Some(next) = seek_boundary(text, &mut cursor, backward) {
		let next_kind = kind_at(next);
		if kind != next_kind {
			let stop = match motion {
				WordMotion::NextStart if next_kind != WordKind::Space => Some(next),
				WordMotion::PreviousStart | WordMotion::NextEnd
					if position != start && kind != WordKind::Space =>
				{
					Some(position)
				}
				_ => None,
			};
			if let Some(stop) = stop {
				count -= 1;
				if count == 0 {
					return text.byte_to_char(stop);
				}
				last_stop = stop;
			}
		}
		position = next;
		kind = next_kind;
	}

	match motion {
		WordMotion::NextStart => text.len_chars(),
		WordMotion::PreviousStart => 0,
		WordMotion::NextEnd => text.byte_to_char(last_stop),
	}
}

fn seek_boundary(
	slice: RopeSlice<'_>,
	cursor: &mut GraphemeCursor,
	backward: bool,
) -> Option<usize> {
	let offset = cursor.cur_cursor();
	if (backward && offset == 0) || (!backward && offset == slice.len_bytes()) {
		return None;
	}
	let at = if backward { offset - 1 } else { offset };
	let (mut chunk, mut start, ..) = slice.chunk_at_byte(at);

	loop {
		let result = if backward {
			cursor.prev_boundary(chunk, start)
		} else {
			cursor.next_boundary(chunk, start)
		};
		match result {
			Ok(value) => return value,
			Err(GraphemeIncomplete::PrevChunk) => (chunk, start, _, _) = slice.chunk_at_byte(start - 1),
			Err(GraphemeIncomplete::NextChunk) => {
				(chunk, start, _, _) = slice.chunk_at_byte(start + chunk.len())
			}
			Err(GraphemeIncomplete::PreContext(end)) => {
				let (context, start, ..) = slice.chunk_at_byte(end - 1);
				cursor.provide_context(&context[..end - start], start);
			}
			Err(GraphemeIncomplete::InvalidOffset) => unreachable!(),
		}
	}
}
