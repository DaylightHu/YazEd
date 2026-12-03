use std::ops::Range;

use ropey::RopeSlice;
use yazi_shared::url::UrlLike;

use super::View;

#[derive(Clone, Debug)]
pub struct ViewOutline {
	symbols:  Vec<OutlineSymbol>,
	selected: usize,
	open:     bool,
}

#[derive(Clone, Debug)]
pub struct OutlineSymbol {
	pub name: String,
	pub row:  usize,
	offset:   usize,
}

impl View {
	pub fn open_outline(&mut self) -> bool {
		if !self.url.ext().is_some_and(|ext| ext == "zig") {
			return false;
		}
		let row = self.cursor_line();
		let outline = self.outline.get_or_insert_with(|| {
			Box::new(ViewOutline { symbols: zig_functions(self.text.slice(..)), selected: 0, open: false })
		});
		let next = outline.symbols.partition_point(|symbol| symbol.offset <= self.cursor);
		let previous = next.saturating_sub(1);
		outline.selected = if outline.symbols.get(next).is_some_and(|symbol| symbol.row == row)
			&& outline.symbols[previous].row != row
		{
			next
		} else {
			previous
		};
		outline.open = true;
		true
	}

	pub fn outline(&self) -> Option<&ViewOutline> { self.outline.as_deref().filter(|o| o.open) }

	pub fn move_outline(&mut self, delta: isize) {
		if let Some(outline) = &mut self.outline
			&& outline.open
		{
			outline.selected =
				outline.selected.saturating_add_signed(delta).min(outline.symbols.len().saturating_sub(1));
		}
	}

	pub fn close_outline(&mut self, jump: bool) {
		let Some(outline) = self.outline.as_mut().filter(|o| o.open) else { return };
		outline.open = false;
		if jump && let Some(symbol) = outline.symbols.get(outline.selected) {
			let offset = symbol.offset;
			self.end_change();
			self.set_cursor(offset);
		}
	}
}

impl ViewOutline {
	pub fn is_empty(&self) -> bool { self.symbols.is_empty() }

	pub fn entries(&self, height: usize) -> impl Iterator<Item = (bool, &OutlineSymbol)> {
		let top = self.selected.saturating_sub(height / 2).min(self.symbols.len().saturating_sub(height));
		self.symbols.iter().enumerate().skip(top).take(height).map(|(i, s)| (i == self.selected, s))
	}
}

enum Token {
	Function,
	Name(Range<usize>),
	OpenParen,
	Other,
}

fn zig_functions(text: RopeSlice<'_>) -> Vec<OutlineSymbol> {
	let mut tokens = zig_tokens(text).peekable();
	let mut symbols = Vec::new();
	while let Some(token) = tokens.next() {
		if !matches!(token, Token::Function) {
			continue;
		}
		let Some(Token::Name(name)) = tokens.peek() else { continue };
		let name = name.clone();
		tokens.next();
		if matches!(tokens.peek(), Some(Token::OpenParen)) {
			symbols.push(OutlineSymbol {
				name:   text.slice(name.clone()).to_string(),
				row:    text.char_to_line(name.start),
				offset: name.start,
			});
		}
	}
	symbols
}

fn zig_tokens(text: RopeSlice<'_>) -> impl Iterator<Item = Token> {
	let mut chars = text.chars().enumerate().peekable();
	std::iter::from_fn(move || {
		while let Some((start, c)) = chars.next() {
			if c.is_whitespace() {
				continue;
			}
			// Zig line comments and multiline string lines both extend to the next newline.
			if matches!(c, '/' | '\\') && chars.next_if(|&(_, next)| next == c).is_some() {
				for (_, ch) in chars.by_ref() {
					if ch == '\n' {
						break;
					}
				}
				continue;
			}
			let quoted_name = c == '@' && chars.next_if(|&(_, ch)| ch == '"').is_some();
			if quoted_name || matches!(c, '"' | '\'') {
				let quote = if quoted_name { '"' } else { c };
				let mut escaped = false;
				for (offset, ch) in chars.by_ref() {
					if ch == '\n' {
						break;
					}
					if ch == quote && !escaped {
						if quoted_name {
							return Some(Token::Name(start..offset + 1));
						}
						break;
					}
					escaped = ch == '\\' && !escaped;
				}
				return Some(Token::Other);
			}
			if c.is_ascii_alphabetic() || c == '_' {
				let mut end = start + 1;
				while let Some((offset, _)) =
					chars.next_if(|&(_, ch)| ch.is_ascii_alphanumeric() || ch == '_')
				{
					end = offset + 1;
				}
				return Some(if c == 'f' && end == start + 2 && text.char(start + 1) == 'n' {
					Token::Function
				} else {
					Token::Name(start..end)
				});
			}
			return Some(if c == '(' { Token::OpenParen } else { Token::Other });
		}
		None
	})
}

#[cfg(test)]
mod tests {
	use std::path::PathBuf;

	use ropey::Rope;
	use yazi_shared::scope::Scope;

	use super::{View, zig_functions};

	#[test]
	fn recognises_zig_declarations_without_matching_strings_comments_or_function_types() {
		let text = Rope::from_str(
			r#"
// fn comment() void {}
const text = "fn string() void {}";
const multiline =
    \\fn multiline() void {}
;
const callback = *const fn (u8) void;
pub fn codepointWidth(cp: u21) usize { return 1; }
const Nested = struct {
    extern fn @"quoted name"
        (arg: usize) void;
};
fn displayWidth() usize { return 1; }
"#,
		);
		let functions = zig_functions(text.slice(..));
		let names: Vec<_> = functions.iter().map(|f| f.name.as_str()).collect();
		assert_eq!(names, ["codepointWidth", r#"@"quoted name""#, "displayWidth"]);
		for function in functions {
			assert_eq!(text.char_to_line(function.offset), function.row);
			assert_eq!(
				text.slice(function.offset..function.offset + function.name.chars().count()).to_string(),
				function.name,
			);
		}
	}

	#[test]
	fn highlights_the_current_function_and_jumps_only_on_confirmation() {
		let text = "fn first() void {}\npub fn second() void {}\n";
		let mut view = View::read(PathBuf::from("outline.zig").into(), text.as_bytes(), &Scope::default())
			.unwrap();
		view.move_to_line(1);
		assert!(view.open_outline());
		assert_eq!(view.outline().unwrap().entries(1).next().unwrap().1.name, "second");
		view.move_outline(-1);
		view.close_outline(false);
		assert_eq!(view.cursor_line(), 1);

		assert!(view.open_outline());
		view.move_outline(-1);
		view.close_outline(true);
		assert_eq!(view.cursor, 3);
		assert!(view.outline().is_none());
		assert!(!view.dirty());

		view.type_text("renamed_");
		assert!(view.open_outline());
		assert_eq!(view.outline().unwrap().entries(1).next().unwrap().1.name, "renamed_first");
	}
}
