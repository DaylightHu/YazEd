use ratatui_core::{buffer::Buffer, layout::Rect, style::{Modifier, Style}};
use yazi_config::THEME;
use yazi_core::tab::{OutlineKind, View as DocumentView, ViewOutline};
use yazi_macro::render;
use yazi_term::event::{KeyCode, KeyEvent, KeyEventKind};

use super::View;

impl View {
	pub(crate) fn outline_key(view: &mut DocumentView, key: &KeyEvent) -> bool {
		let code = key.shifted_code();
		if view.outline().is_none() || code == KeyCode::Fn(6) {
			return false;
		}
		if !key.modifiers.is_literal() {
			return true;
		}
		match code {
			KeyCode::Char('j') | KeyCode::Down => view.move_outline(1),
			KeyCode::Char('k') | KeyCode::Up => view.move_outline(-1),
			KeyCode::Char(' ') | KeyCode::Enter if key.kind == KeyEventKind::Press => {
				view.close_outline(true);
				Self::redraw(view, true);
				return true;
			}
			KeyCode::Escape => view.close_outline(false),
			_ => return true,
		}
		render!();
		true
	}
}

pub(super) fn render(outline: &ViewOutline, area: Rect, buf: &mut Buffer) -> Rect {
	if area.width < 3 || area.height < 2 {
		return area;
	}
	let width = if area.width < 40 { area.width } else { (area.width / 3).clamp(18, 34) };
	let code = Rect { width: area.width - width, ..area };
	let pane = Rect::new(code.right(), area.y, width, area.height);
	let style = Style::default();
	for y in pane.y..pane.bottom() {
		buf[(pane.x, y)].set_symbol("│").set_style(THEME.mgr.border_style.get().0);
	}
	let x = pane.x + 1;
	let width = usize::from(pane.width - 1);
	buf.set_stringn(x, pane.y, " Outline", width, style.add_modifier(Modifier::BOLD));
	let height = usize::from(pane.height - 1 - u16::from(pane.height > 2));
	if outline.is_empty() {
		buf.set_stringn(x, pane.y + 1, " No declarations", width, style.add_modifier(Modifier::DIM));
	}
	for (i, (selected, symbol)) in outline.entries(height).enumerate() {
		let y = pane.y + 1 + i as u16;
		let row_style = if selected { THEME.input.selected.get().0 } else { style };
		if selected {
			buf.set_style(Rect::new(x, y, width as u16, 1), row_style);
		}
		let mark = if selected { "›" } else { " " };
		let kind = match symbol.kind {
			OutlineKind::Function => "fn",
			OutlineKind::Struct => "struct",
		};
		let label = format!("{mark} {kind} {}", symbol.name);
		let line = (symbol.row + 1).to_string();
		let line_width = if width >= 16 { line.len() + 1 } else { 0 };
		buf.set_stringn(x, y, label, width - line_width, row_style);
		if line_width != 0 {
			buf.set_stringn(pane.right() - line.len() as u16, y, &line, line.len(), row_style);
		}
	}
	if pane.height > 2 {
		buf.set_stringn(x, pane.bottom() - 1, " j/k  Space  Esc", width, style.add_modifier(Modifier::DIM));
	}
	code
}
