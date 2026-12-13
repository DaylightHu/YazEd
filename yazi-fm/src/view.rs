use std::{fs::{self, File, OpenOptions}, io::{self, BufReader, BufWriter, Write}, path::Path};

use anyhow::{Context, Result, ensure};
use ratatui_core::{buffer::Buffer, layout::Rect, style::{Modifier, Style}};
use yazi_actor::act;
use yazi_boot::BOOT;
use yazi_config::{LAYOUT, THEME, popup::ConfirmCfg};
use yazi_core::{Ctx, input::{ViewPrompt, ViewPromptKind}, mgr::OpenOpt, tab::{FileStamp, View as DocumentView, ViewSelectionOp, ViewSelectionSpan, WordMotion, cell_width, grapheme_text, graphemes}};
use yazi_macro::{emit, impl_data_any, relay, render, succ};
use yazi_proxy::ConfirmProxy;
use yazi_scheduler::NotifyProxy;
use yazi_shared::{data::Data, event::ActionCow, scope::Scope, url::{UrlBuf, UrlLike}};
use yazi_term::event::{KeyCode, KeyEvent, KeyEventKind};
use yazi_widgets::input::InputOpt;

mod outline;

#[derive(Clone, Debug)]
struct SaveResult {
	result: Result<Option<FileStamp>, String>,
	close:  bool,
}

impl_data_any!(SaveResult);

pub(super) struct View;

impl View {
	pub(super) fn open(cx: &mut Ctx, action: ActionCow) -> Result<Data> {
		if let Some(scope) = cx.tab_mut().view_load.take() {
			scope.cancel();
		}
		if BOOT.chooser_file.is_some() || !cx.tab().mode.is_normal() {
			return act!(mgr:open, cx, action);
		}
		if cx.tab().selected.is_empty() && cx.hovered().is_some_and(|file| file.is_dir()) {
			return act!(mgr:enter, cx);
		}

		let url = {
			let mut files = cx.tab().selected_or_hovered_files();
			match (files.next(), files.next()) {
				(Some(file), None) if file.is_file() && file.as_local().is_some() => Some(file.url.clone()),
				_ => None,
			}
		};
		let Some(url) = url else {
			return act!(mgr:open, cx, action);
		};
		Self::open_url(cx, url, true)
	}

	pub(super) fn open_url(cx: &mut Ctx, url: UrlBuf, external_fallback: bool) -> Result<Data> {
		if let Some(view) = &mut cx.tab_mut().view
			&& view.url == url
		{
			view.focused = true;
			succ!(render!());
		}

		if cx.tab().view.as_ref().is_some_and(DocumentView::protect) {
			succ!();
		}

		let cwd = cx.cwd().clone();
		let scope = cx.tab().scope.child();
		cx.tab_mut().view_load = Some(scope.clone());
		tokio::spawn(async move {
			let view = tokio::task::spawn_blocking({
				let (url, scope) = (url.clone(), scope.clone());
				move || Self::load(url, &scope)
			})
			.await
			.ok()
			.flatten();
			if scope.is_cancelled() {
				return;
			}

			let mut action = relay!(mgr:view_opened).with_scope(scope).with("cwd", cwd).with("url", url);
			if let Some(view) = view {
				action = action.with_any("view", view);
			} else if !external_fallback {
				// A binary or unreadable startup file should stay selected in the manager.
				action = action.with("reveal-only", true);
			}
			emit!(Call(action));
		});
		succ!();
	}

	fn load(url: UrlBuf, scope: &Scope) -> Option<DocumentView> {
		let mut options = OpenOptions::new();
		options.read(true);
		#[cfg(unix)]
		{
			use std::os::unix::fs::OpenOptionsExt;
			options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
		}

		if scope.is_cancelled() {
			return None;
		}
		let file = options.open(url.as_local()?).ok()?;
		let meta = file.metadata().ok()?;
		if !meta.is_file() {
			return None;
		}

		let mut document =
			DocumentView::read(url, BufReader::with_capacity(64 * 1024, &file), scope).ok()?;
		let before = FileStamp::new(&meta).ok();
		let after = FileStamp::new(&file.metadata().ok()?).ok();
		document.stamp = before.filter(|_| before == after);
		Some(document)
	}

	pub(super) fn opened(cx: &mut Ctx, mut action: ActionCow) -> Result<Data> {
		cx.tab_mut().view_load = None;
		if action.bool("reveal-only") {
			succ!();
		}
		if let Some(view) = action.take_any("view") {
			if cx.tab().view.as_ref().is_some_and(DocumentView::protect) {
				succ!();
			}
			if cx.tab == cx.mgr.tabs.cursor && cx.tab().view.is_none() {
				cx.preview_mut().reset();
			}
			cx.tab_mut().view = Some(view);
			succ!(render!());
		}

		act!(
			mgr:open,
			cx,
			OpenOpt {
				cwd:         Some(action.take("cwd")?),
				targets:     vec![action.take("url")?],
				interactive: false,
				hovered:     false,
			}
		)
	}

	pub(super) fn action(cx: &mut Ctx, mut action: ActionCow) -> Result<Data> {
		match action.name.as_ref() {
			"command" => return Self::show_prompt(cx, ViewPromptKind::Command),
			"search" => {
				return Self::show_prompt(cx, ViewPromptKind::Search { backward: action.bool("backward") });
			}
			"save" => return Self::save(cx, false),
			"saved" => return Self::saved(cx, action),
			"discard" => return Self::discard(cx),
			"discard_confirmed" => {
				let url: UrlBuf = action.take("url")?;
				if cx.tab().view.as_ref().is_some_and(|v| v.url == url && v.dirty() && !v.saving) {
					return Self::close(cx);
				}
				succ!();
			}
			_ => {}
		}

		let Some(view) = &mut cx.core.mgr.tabs[cx.tab].view else { succ!() };
		if action.name == "focus" {
			view.close_outline(false);
			view.end_change();
			view.focused = !view.focused;
			succ!(render!());
		}

		if matches!(action.name.as_ref(), "escape" | "close") {
			let cleared_count = view.clear_count();
			if view.cancel_visual() {
				succ!(render!());
			}
			if view.insert {
				view.end_change();
				view.insert = false;
				succ!(render!());
			}
			if cleared_count {
				succ!(render!());
			}
			if action.name == "escape" || view.protect() {
				succ!();
			}
			return Self::close(cx);
		}

		let height = LAYOUT.get().view.height.saturating_sub(1).max(1) as isize;
		if !matches!(action.name.as_ref(), "count" | "left" | "right" | "up" | "down" | "word") {
			view.clear_count();
		}
		match action.name.as_ref() {
			"outline" if view.focused && !view.insert && !view.saving && view.visual_mode().is_none() => {
				if !view.open_outline() {
					NotifyProxy::push_warn("Outline", "Supported file type: Zig (.zig).");
				}
				succ!(render!());
			}
			"count" if !view.insert => {
				let digit = action.str(0).parse::<usize>().unwrap_or_default().min(9);
				if digit == 0 && view.pending_count().is_none() {
					view.line_edge(false);
				} else {
					view.push_count(digit);
				}
				succ!(render!());
			}
			"match_bracket" if !view.insert => {
				let changed = view.jump_matching_bracket();
				succ!(Self::redraw(view, changed));
			}
			"repeat_search" if !view.insert => {
				if let Some(found) = view.repeat_search(action.bool("reverse")) {
					Self::search_result(view, found);
				}
				succ!();
			}
			"visual" if !view.saving && !view.insert => view.toggle_visual(action.bool("linewise")),
			"visual_swap" => {
				let changed = view.swap_visual_end();
				succ!(Self::redraw(view, changed));
			}
			"visual_yank" | "visual_change" | "visual_delete" | "delete"
				if !view.saving && view.visual_mode().is_some() =>
			{
				let op = match action.name.as_ref() {
					"visual_yank" => ViewSelectionOp::Yank,
					"visual_change" => ViewSelectionOp::Change,
					_ => ViewSelectionOp::Delete,
				};
				if let Some(register) = view.finish_visual(op) {
					cx.core.view_register = Some(register);
				}
			}
			"put" if !view.saving && !view.insert && view.visual_mode().is_none() => {
				let changed = cx
					.core
					.view_register
					.as_ref()
					.is_some_and(|register| view.put_register(register, action.bool("before")));
				succ!(Self::redraw(view, changed));
			}
			"insert" if !view.saving && !view.insert && view.visual_mode().is_none() => {
				view.enter_insert(action.bool("after"));
			}
			"undo" if !view.saving && view.visual_mode().is_none() => {
				let changed = view.undo();
				succ!(Self::redraw(view, changed));
			}
			"delete" if !view.saving => {
				let changed = view.delete(false);
				succ!(Self::redraw(view, changed));
			}
			"left" => {
				let count = view.take_count();
				view.horizontal_count(true, count);
			}
			"right" => {
				let count = view.take_count();
				view.horizontal_count(false, count);
			}
			"word" if !view.insert => {
				let count = view.take_count();
				let motion = match action.str(0) {
					"next" => WordMotion::NextStart,
					"previous" => WordMotion::PreviousStart,
					"end" => WordMotion::NextEnd,
					_ => succ!(),
				};
				view.move_word(motion, count);
			}
			"up" => {
				let count = view.take_count().min(isize::MAX as usize) as isize;
				view.vertical(-count);
			}
			"down" => {
				let count = view.take_count().min(isize::MAX as usize) as isize;
				view.vertical(count);
			}
			"page_up" => view.vertical(-height),
			"page_down" => view.vertical(height),
			"home" => view.line_edge(false),
			"end" => view.line_edge(true),
			"top" => view.move_to_line(0),
			"bottom" => view.move_to_line(view.line_count() - 1),
			_ => succ!(),
		}
		succ!(Self::redraw(view, true));
	}

	pub(super) fn insert_key(view: &mut DocumentView, key: &KeyEvent) -> bool {
		if key.kind == KeyEventKind::Release {
			return false;
		}
		let visual = view.visual_mode();
		if !view.insert && visual.is_none() {
			return false;
		}
		let mut bytes = [0; 4];
		let text = key.text(&mut bytes);
		let single = text.and_then(|text| {
			let mut chars = text.chars();
			chars.next().filter(|_| chars.next().is_none())
		});
		let literal = key.modifiers.is_literal();
		if let Some(linewise) = visual
			&& !view.saving
		{
			let changed = match key.code {
				KeyCode::Tab if literal && linewise => Some(view.indent_visual(false)),
				KeyCode::Backspace if literal && linewise => Some(view.indent_visual(true)),
				_ => single.is_some_and(|c| view.surround_visual(c)).then_some(true),
			};
			if let Some(changed) = changed {
				Self::redraw(view, changed);
				return true;
			}
		}
		if !view.insert {
			return false;
		}

		let changed = if literal && key.code == KeyCode::Backspace {
			!view.saving && view.smart_backspace()
		} else if literal && key.code == KeyCode::Enter {
			!view.saving && view.insert_newline()
		} else if literal && key.code == KeyCode::Tab {
			!view.saving && view.insert_indent()
		} else if let Some(text) = text {
			!view.saving
				&& if text.contains(char::is_control) {
					view.paste(text)
				} else {
					single.is_some_and(|c| view.type_delimiter(c)) || view.type_text(text)
				}
		} else {
			return false;
		};
		Self::redraw(view, changed);
		true
	}

	pub(super) fn paste(view: &mut DocumentView, text: &str) {
		let changed = view.insert && !view.saving && view.paste(text);
		Self::redraw(view, changed);
	}

	fn redraw(view: &mut DocumentView, changed: bool) {
		if changed {
			let area = LAYOUT.get().view;
			view.reveal(area.width as usize, area.height.saturating_sub(1) as usize);
			render!();
		}
	}

	fn close(cx: &mut Ctx) -> Result<Data> {
		let tab = cx.tab_mut();
		if let Some(scope) = tab.view_load.take() {
			scope.cancel();
		}
		succ!(render!(tab.view.take().is_some()));
	}

	fn show_prompt(cx: &mut Ctx, kind: ViewPromptKind) -> Result<Data> {
		let tab = cx.tab_mut();
		let Some(view) = tab.view.as_ref().filter(|view| view.focused && !view.insert) else {
			succ!();
		};
		let prompt = ViewPrompt { tab: tab.id, url: view.url.clone(), kind };
		if let Some(load) = tab.view_load.take() {
			load.cancel();
		}

		act!(input:show, cx, InputOpt::default())?;
		cx.input.main.view_prompt = Some(prompt);
		let area = cx.input.main_field_area(&cx.mgr);
		cx.input.main.repos(area);
		succ!();
	}

	pub(super) fn submit_prompt(cx: &mut Ctx, action: ActionCow) -> Result<Data> {
		let Some(prompt) = cx.input.main.view_prompt.take() else { succ!() };
		let text = cx.input.main.value().to_owned();
		act!(input:close, cx, action)?;

		if cx.tab != cx.mgr.tabs.cursor || cx.tab().id != prompt.tab {
			succ!();
		}
		let Some(view) = cx
			.tab_mut()
			.view
			.as_mut()
			.filter(|view| view.url == prompt.url && view.focused && !view.insert)
		else {
			succ!();
		};

		if let ViewPromptKind::Search { backward } = prompt.kind {
			if !text.is_empty() {
				let found = view.start_search(text, backward);
				Self::search_result(view, found);
			}
			succ!();
		}

		match text.trim() {
			"" => succ!(),
			"w" => Self::save(cx, false),
			"wq" => Self::save(cx, true),
			"q" => {
				if view.protect() {
					succ!();
				}
				Self::close(cx)
			}
			"q!" => {
				if view.saving {
					succ!(view.protect());
				}
				Self::close(cx)
			}
			other => succ!(NotifyProxy::push_warn("Unknown editor command", format!(":{other}"))),
		}
	}

	fn search_result(view: &mut DocumentView, found: bool) {
		if found {
			Self::redraw(view, true);
		} else {
			NotifyProxy::push_warn("No match", "The text was not found in this file.");
			render!();
		}
	}

	fn discard(cx: &mut Ctx) -> Result<Data> {
		let Some(view) = cx.tab().view.as_ref().filter(|v| !v.insert && v.dirty() && !v.saving) else {
			succ!();
		};
		let url = view.url.clone();
		let cfg = ConfirmCfg::discard_text(url.display().to_string());
		let scope = cx.tab().scope.clone();
		tokio::spawn(async move {
			if ConfirmProxy::show(cfg).await {
				emit!(Call(relay!(view:discard_confirmed).with_scope(scope).with("url", url)));
			}
		});
		succ!();
	}

	fn save(cx: &mut Ctx, close: bool) -> Result<Data> {
		if close && cx.tab().view.as_ref().is_some_and(|view| !view.dirty() && !view.saving) {
			return Self::close(cx);
		}

		if cx.tabs().iter().any(|tab| tab.view.as_ref().is_some_and(|v| v.saving)) {
			NotifyProxy::push_warn("Saving text", "Wait for the current save to finish.");
			succ!();
		}

		let scope = cx.tab().scope.clone();
		let Some(view) = cx.tab_mut().view.as_mut().filter(|v| v.dirty()) else { succ!() };
		let Some(stamp) = view.stamp else {
			NotifyProxy::push_error(
				"Save failed",
				"File changed or could not be verified. Changes are still in the editor.",
			);
			succ!();
		};
		let url = view.url.clone();
		let (text, bom) = view.snapshot();
		tokio::spawn(async move {
			let result = tokio::task::spawn_blocking(move || {
				let path = url.as_local().context("The file is no longer local")?;
				Self::write_file(path, stamp, |file| {
					if bom {
						file.write_all("\u{feff}".as_bytes())?;
					}
					text.write_to(file)
				})
			})
			.await
			.unwrap_or_else(|e| Err(e.into()));
			let result = SaveResult { result: result.map_err(|e| format!("{e:#}")), close };
			emit!(Call(relay!(view:saved).with_scope(scope).with_any("result", result)));
		});
		succ!(render!());
	}

	fn saved(cx: &mut Ctx, mut action: ActionCow) -> Result<Data> {
		let SaveResult { result, close } = action.take_any("result").context("Missing save result")?;
		let Some(view) = cx.tab_mut().view.as_mut() else { succ!() };
		view.saving = false;
		match result {
			Ok(stamp) => {
				view.mark_saved(stamp);
				if close {
					return Self::close(cx);
				}
			}
			Err(e) => {
				NotifyProxy::push_error("Save failed", format!("{e}. Changes are still in the editor."))
			}
		}
		succ!(render!());
	}

	fn write_file(
		path: &Path,
		stamp: FileStamp,
		write: impl FnOnce(&mut dyn Write) -> io::Result<()>,
	) -> Result<Option<FileStamp>> {
		let meta = Self::check_file(path, stamp)?;
		let dir =
			path.parent().filter(|p| !p.as_os_str().is_empty()).context("Missing parent directory")?;
		let mut opts = fs::OpenOptions::new();
		opts.write(true);
		#[cfg(unix)]
		{
			use std::os::unix::fs::OpenOptionsExt;

			use rustix::fs::OFlags;
			opts.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
		}
		let original = opts.open(path).context("Cannot open the original file for writing")?;
		ensure!(FileStamp::new(&original.metadata()?)? == stamp, "The file changed on disk");

		let mut pending =
			tempfile::NamedTempFile::new_in(dir).context("Cannot create a temporary file")?;
		{
			let mut writer = BufWriter::with_capacity(64 * 1024, pending.as_file_mut());
			write(&mut writer).context("Cannot write the temporary file")?;
			writer.flush().context("Cannot flush the temporary file")?;
		}
		#[cfg(unix)]
		{
			use std::os::unix::fs::MetadataExt;

			use rustix::{fs::fchown, process::{Gid, Uid}};
			let current = pending.as_file().metadata()?;
			let uid = (meta.uid() != current.uid()).then(|| Uid::from_raw(meta.uid()));
			let gid = (meta.gid() != current.gid()).then(|| Gid::from_raw(meta.gid()));
			if uid.is_some() || gid.is_some() {
				fchown(pending.as_file(), uid, gid).context("Cannot preserve file ownership")?;
			}
		}
		pending
			.as_file()
			.set_permissions(meta.permissions())
			.context("Cannot preserve file permissions")?;
		#[cfg(target_os = "linux")]
		Self::copy_attributes(&original, pending.as_file())
			.context("Cannot preserve file attributes")?;
		pending.as_file().sync_all().context("Cannot sync the temporary file")?;

		Self::check_file(path, stamp)?;
		drop(original);
		let saved =
			pending.persist(path).map_err(|e| e.error).context("Cannot replace the original file")?;
		Ok(saved.metadata().ok().and_then(|m| FileStamp::new(&m).ok()))
	}

	fn check_file(path: &Path, stamp: FileStamp) -> Result<fs::Metadata> {
		let meta = fs::symlink_metadata(path).context("Cannot verify the original file")?;
		ensure!(meta.is_file(), "Saving requires a regular file, without a symbolic link");
		#[cfg(unix)]
		{
			use std::os::unix::fs::MetadataExt;
			ensure!(meta.nlink() == 1, "Saving a file with hard links would break the links");
		}
		ensure!(FileStamp::new(&meta)? == stamp, "The file changed on disk");
		Ok(meta)
	}

	#[cfg(target_os = "linux")]
	fn copy_attributes(original: &File, pending: &File) -> Result<()> {
		use rustix::{fs::{XattrFlags, fgetxattr, fgetxattr_query, flistxattr, flistxattr_query, fsetxattr}, io::Errno};

		let len = match flistxattr_query(original) {
			Err(Errno::OPNOTSUPP) => return Ok(()),
			result => result?,
		};
		if len == 0 {
			return Ok(());
		}
		let mut names = vec![0; len];
		let n = flistxattr(original, names.as_mut_slice())?;
		for name in names[..n].split(|&b| b == 0).filter(|s| !s.is_empty()) {
			let mut value = vec![0; fgetxattr_query(original, name)?];
			let n = fgetxattr(original, name, value.as_mut_slice())?;
			fsetxattr(pending, name, &value[..n], XattrFlags::empty())?;
		}
		Ok(())
	}

	pub(super) fn render(view: &mut DocumentView, area: Rect, buf: &mut Buffer) {
		let mut area = LAYOUT.get().view.intersection(area);
		if let Some(outline) = view.outline() {
			area = outline::render(outline, area, buf);
		}
		if area.is_empty() {
			return;
		}

		let style = Style::default();
		let (mode, mode_style) = if view.saving {
			(" SAVING ", THEME.status.progress_label.get().0)
		} else if view.insert {
			(" -- INSERT -- ", THEME.mode.insert_main.get().0)
		} else if let Some(linewise) = view.visual_mode() {
			let label = if linewise { " VISUAL LINE " } else { " VISUAL " };
			(label, THEME.mode.select_main.get().0)
		} else {
			(" NORMAL ", THEME.mode.normal_main.get().0)
		};
		let mode_style = if view.focused { mode_style } else { style.add_modifier(Modifier::DIM) };
		let status_y = area.bottom() - 1;
		let marker = if view.dirty() { " * | " } else { " | " };
		let (x, _) = buf.set_stringn(area.x, status_y, mode, area.width as usize, mode_style);
		let (x, _) = if let Some(count) = view.pending_count() {
			buf.set_stringn(x, status_y, format!(" {count} "), (area.right() - x) as usize, mode_style)
		} else {
			(x, status_y)
		};
		let (x, _) = buf.set_stringn(x, status_y, marker, (area.right() - x) as usize, style);
		if let Some(name) = view.url.name() {
			let (end, _) = buf.set_stringn(x, status_y, name.to_string_lossy(), (area.right() - x) as usize, style);
			if view.focused && view.insert && let Some(assist) = &view.assist {
				let detail = assist.items.get(assist.selected).map(|item| item.detail.as_str())
					.filter(|text| !text.is_empty()).or(assist.status.as_deref());
				if let Some(detail) = detail {
					buf.set_stringn(end, status_y, format!(" | {detail}"), (area.right() - end) as usize, style);
				}
			}
		}

		let full_width = area.width as usize;
		let gutter = view.gutter_width(full_width);
		let width = full_width.saturating_sub(gutter).max(1);
		let text_x = area.x + gutter as u16;
		let height = area.height as usize - 1;
		let (top, left) = view.viewport(full_width, height);
		let rows = top..(top + height).min(view.line_count());
		view.prepare_syntax(rows.clone(), || emit!(Call(relay!(app:view_syntax_ready))));
		let visual = view.visual_span();
		let visual_style = THEME.input.selected.get().0;
		let cursor_row = view.cursor_line();
		let digits = gutter.saturating_sub(1);
		let bracket_match = view.matching_bracket_bytes(20_000);
		let indent_guides = view.indent_guides(rows.clone());
		for ((y, row), guides) in (area.y..status_y).zip(rows).zip(indent_guides) {
			if gutter > 0 {
				let number = if row == cursor_row { row + 1 } else { row.abs_diff(cursor_row) };
				let number_style = if row == cursor_row {
					mode_style.add_modifier(Modifier::BOLD)
				} else {
					style.add_modifier(Modifier::DIM)
				};
				buf.set_stringn(area.x, y, format!("{number:>digits$} "), gutter, number_style);
			}
			let mut col = 0;
			let mut byte = 0;
			let line_byte = view.line_byte(row);
			let highlight = view.match_on_line(row);
			let mut syntax = view.syntax_styles(row).iter().peekable();
			let (whole_line, selection) = match &visual {
				Some(ViewSelectionSpan::Lines(lines)) => (lines.contains(&row), None),
				Some(ViewSelectionSpan::Bytes(bytes)) => {
					let start = view.line_byte(row);
					(false, Some(bytes.start.saturating_sub(start)..bytes.end.saturating_sub(start)))
				}
				None => (false, None),
			};
			let line = view.line(row);
			if whole_line {
				buf.set_style(Rect::new(text_x, y, width as u16, 1), visual_style);
			}
			for g in graphemes(line) {
				let start = col;
				let start_byte = byte;
				col += cell_width(g, col);
				byte += g.len_bytes();
				if col > left + width {
					break;
				}
				if start < left || col == start {
					continue;
				}

				// Style an entire grapheme with the syntax style at its first byte.
				while syntax.peek().is_some_and(|(end, _)| *end <= start_byte) {
					syntax.next();
				}
				let mut cell_style = syntax.peek().map_or(style, |(_, style)| *style);
				if highlight.as_ref().is_some_and(|range| start_byte < range.end && byte > range.start) {
					cell_style = cell_style.patch(THEME.mgr.find_keyword.get().0);
				}
				let global_byte = line_byte + start_byte;
				if bracket_match.is_some_and(|(at, mate)| global_byte == at || global_byte == mate) {
					cell_style = cell_style.patch(
						THEME.mgr.find_keyword.get().0.add_modifier(Modifier::BOLD),
					);
				}
				if whole_line
					|| selection.as_ref().is_some_and(|range| start_byte < range.end && byte > range.start)
				{
					cell_style = cell_style.patch(visual_style);
				}

				let x = text_x + (start - left) as u16;
				if g.char(0) != '\t' {
					buf.set_stringn(x, y, grapheme_text(g), col - start, cell_style);
				} else if cell_style != style {
					buf.set_style(Rect::new(x, y, (col - start) as u16, 1), cell_style);
				}
			}
			for guide in guides {
				if !(left..left + width).contains(&guide) {
					continue;
				}
				let cell = &mut buf[(text_x + (guide - left) as u16, y)];
				if cell.symbol() == " " {
					let guide_style = cell.style().add_modifier(Modifier::DIM);
					cell.set_symbol("│").set_style(guide_style);
				}
			}
			if (left..left + width).contains(&col)
				&& selection.as_ref().is_some_and(|range| range.contains(&line.len_bytes()))
			{
				// Show an inclusive selection of a line ending, even on an empty row.
				buf.set_style(Rect::new(text_x + (col - left) as u16, y, 1, 1), visual_style);
			}
		}
		crate::assist::Assist::render(view, area, buf);
	}
}
