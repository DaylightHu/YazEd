use std::{borrow::Cow, iter::Peekable, ops::Range};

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
	pub kind: OutlineKind,
	offset:   usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutlineKind {
	Function,
	Struct,
}

impl View {
	pub fn open_outline(&mut self) -> bool {
		if !self.url.ext().is_some_and(|ext| ext == "zig") {
			return false;
		}
		let row = self.cursor_line();
		let outline = self.outline.get_or_insert_with(|| {
			Box::new(ViewOutline { symbols: zig_symbols(self.text.slice(..)), selected: 0, open: false })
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

#[derive(PartialEq)]
enum Token {
	Function,
	Constant,
	Struct,
	Layout,
	Type,
	Name(Range<usize>),
	OpenParen,
	OpenBrace,
	Colon,
	Equal,
	Other,
}

fn zig_symbols(text: RopeSlice<'_>) -> Vec<OutlineSymbol> {
	let mut tokens = zig_tokens(text).peekable();
	let mut symbols = Vec::new();
	while let Some(token) = tokens.next() {
		let kind = match token {
			Token::Function => OutlineKind::Function,
			Token::Constant => OutlineKind::Struct,
			_ => continue,
		};
		let Some(Token::Name(name)) = tokens.next_if(|token| matches!(token, Token::Name(_))) else {
			continue;
		};
		let declared = match kind {
			OutlineKind::Function => tokens.peek() == Some(&Token::OpenParen),
			OutlineKind::Struct => zig_struct(&mut tokens),
		};
		if declared {
			symbols.push(OutlineSymbol {
				name:   text.slice(name.clone()).to_string(),
				row:    text.char_to_line(name.start),
				kind,
				offset: name.start,
			});
		}
	}
	symbols
}

fn zig_struct(tokens: &mut Peekable<impl Iterator<Item = Token>>) -> bool {
	if tokens.next_if_eq(&Token::Colon).is_some() && tokens.next_if_eq(&Token::Type).is_none() {
		return false;
	}
	if tokens.next_if_eq(&Token::Equal).is_none() {
		return false;
	}
	tokens.next_if_eq(&Token::Layout);
	tokens.next_if_eq(&Token::Struct).is_some()
		&& matches!(tokens.peek(), Some(Token::OpenBrace | Token::OpenParen))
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
				let range = start..end;
				let word: Cow<'_, str> = text.slice(range.clone()).into();
				return Some(match word.as_ref() {
					"fn" => Token::Function,
					"const" => Token::Constant,
					"struct" => Token::Struct,
					"packed" | "extern" => Token::Layout,
					"type" => Token::Type,
					_ => Token::Name(range),
				});
			}
			return Some(match c {
				'(' => Token::OpenParen,
				'{' => Token::OpenBrace,
				':' => Token::Colon,
				'=' => Token::Equal,
				_ => Token::Other,
			});
		}
		None
	})
}

#[cfg(test)]
mod tests {
	use std::path::PathBuf;

	use ropey::Rope;
	use yazi_shared::scope::Scope;

	use super::{OutlineKind::{Function, Struct}, View, zig_symbols};

	#[test]
	fn recognises_zig_declarations_without_matching_strings_comments_or_function_types() {
		let text = Rope::from_str(
			r#"
// fn comment() void {}
// const Comment = struct {};
const text = "const StringOnly = struct {}; fn string() void {}";
const multiline =
    \\const Multiline = struct {}; fn multiline() void {}
;
const callback = *const fn (u8) void;
pub fn codepointWidth(cp: u21) usize { return 1; }
const Nested = struct {
    extern fn @"quoted name"
        (arg: usize) void;
};
pub const Truncated: type = struct { end: usize };
const Flags = packed struct(u8) { flag: bool, rest: u7 };
const @"External type" = extern struct { value: c_int };
const Alias = Nested;
fn make() type { return struct {}; }
fn displayWidth() usize { return 1; }
"#,
		);
		let symbols = zig_symbols(text.slice(..));
		let declarations: Vec<_> = symbols.iter().map(|s| (s.name.as_str(), s.kind)).collect();
		assert_eq!(
			declarations,
			[
				("codepointWidth", Function),
				("Nested", Struct),
				(r#"@"quoted name""#, Function),
				("Truncated", Struct),
				("Flags", Struct),
				(r#"@"External type""#, Struct),
				("make", Function),
				("displayWidth", Function),
			],
		);
		for symbol in symbols {
			assert_eq!(text.char_to_line(symbol.offset), symbol.row);
			assert_eq!(
				text.slice(symbol.offset..symbol.offset + symbol.name.chars().count()).to_string(),
				symbol.name,
			);
		}
	}

	#[test]
	fn highlights_the_current_function_and_jumps_only_on_confirmation() {
		let text = "const Truncated = struct {};\nfn first() void {}\npub fn second() void {}\n";
		let mut view = View::read(PathBuf::from("outline.zig").into(), text.as_bytes(), &Scope::default())
			.unwrap();
		view.move_to_line(2);
		assert!(view.open_outline());
		assert_eq!(view.outline().unwrap().entries(1).next().unwrap().1.name, "second");
		view.move_outline(-1);
		view.close_outline(false);
		assert_eq!(view.cursor_line(), 2);

		assert!(view.open_outline());
		view.move_outline(-2);
		view.close_outline(true);
		assert_eq!(view.cursor, 6);
		assert!(view.outline().is_none());
		assert!(!view.dirty());

		view.type_text("Renamed");
		assert!(view.open_outline());
		assert_eq!(view.outline().unwrap().entries(1).next().unwrap().1.name, "RenamedTruncated");
	}
}
