//! The served form of a page's `.css` template: the stylesheet text the engine inlines, minified.
//!
//! A page inlines its stylesheets, a `<link>` to the static tree and an `{% include %}` of a `.css` file alike, so
//! their bytes ride the document that the link carries before the first paint. `minify` drops each comment and
//! collapses each run of whitespace to one space. It then drops that space where no token needs one: beside
//! `{ } ; , >`, and after a `:`. A space before a `:` stays, because `a :hover` and `a:hover` select different
//! elements, and a `{` keeps its space before `#`, `%` or `{`, because those open a template tag. A string, a
//! `url(...)` and a backslash escape keep their bytes, including the space that ends a hex escape.
//! `USE_MINIFIED_INLINE_CSS` turns the form on: unset or `1` serves it, and `0` or `false` (any case) serves each
//! stylesheet as the file has it.

use super::minified_inline_script::enabled_from_value;

/// The environment variable that turns the minified stylesheet form on or off.
pub const USE_MINIFIED_INLINE_CSS: &str = "USE_MINIFIED_INLINE_CSS";

/// Whether the switch leaves the minified form on, read from [`USE_MINIFIED_INLINE_CSS`].
pub fn enabled_from_env() -> bool {
  enabled_from_value(std::env::var(USE_MINIFIED_INLINE_CSS))
}

/// The minified form of one stylesheet's text.
pub fn minify(css: &str) -> String {
  let chars: Vec<char> = css.chars().collect();
  let mut out = String::with_capacity(css.len());
  // Whether whitespace or a comment stands before the next token.
  let mut gap = false;
  let mut i = 0;
  while i < chars.len() {
    let c = chars[i];
    if c == '/' && chars.get(i + 1) == Some(&'*') {
      i = skip_comment(&chars, i + 2);
      gap = true;
    } else if c.is_whitespace() {
      gap = true;
      i += 1;
    } else {
      if gap && needs_space(out.chars().next_back(), c) {
        out.push(' ');
      }
      gap = false;
      i = match c {
        '"' | '\'' => copy_string(&chars, i, &mut out),
        '\\' => copy_escape(&chars, i, &mut out),
        'u' | 'U' if is_url_start(&chars, i) => copy_url(&chars, i, &mut out),
        _ => {
          out.push(c);
          i + 1
        }
      };
    }
  }
  out
}

/// The index after the comment's closing `*/`, or the end of the text when the comment never closes.
fn skip_comment(chars: &[char], start: usize) -> usize {
  let mut i = start;
  while i + 1 < chars.len() {
    if chars[i] == '*' && chars[i + 1] == '/' {
      return i + 2;
    }
    i += 1;
  }
  chars.len()
}

/// Whether a space between `prev` and `next` is needed. None of `{ } ; , >` needs one beside it, and a `:` takes none
/// after it. A space before a `:` stays, since it marks a descendant selector. A `{` keeps its space before `#`, `%`
/// or `{`, because each of those pairs opens a template tag in the engine that reads the stylesheet. A `:` keeps its
/// space before `;` or `}`, so an empty custom property such as `--x: ;` keeps the form that every engine reads.
fn needs_space(prev: Option<char>, next: char) -> bool {
  const NO_SPACE_AFTER: &[char] = &['{', '}', ';', ',', '>', ':', '('];
  const NO_SPACE_BEFORE: &[char] = &['{', '}', ';', ',', '>', ')'];
  match prev {
    None => false,
    Some('{') if matches!(next, '#' | '%' | '{') => true,
    Some(':') if matches!(next, ';' | '}') => true,
    Some(prev) => !NO_SPACE_AFTER.contains(&prev) && !NO_SPACE_BEFORE.contains(&next),
  }
}

/// Copies the string that opens at `start` through its closing quote, and returns the index after it.
fn copy_string(chars: &[char], start: usize, out: &mut String) -> usize {
  let quote = chars[start];
  out.push(quote);
  let mut i = start + 1;
  while i < chars.len() {
    let c = chars[i];
    out.push(c);
    i += 1;
    if c == '\\' {
      if i < chars.len() {
        out.push(chars[i]);
        i += 1;
      }
    } else if c == quote {
      break;
    }
  }
  i
}

/// Copies the backslash escape that opens at `start`, and returns the index after it. A hex escape takes up to six
/// digits and the one whitespace character that ends it, and that character is part of the escape.
fn copy_escape(chars: &[char], start: usize, out: &mut String) -> usize {
  out.push('\\');
  let mut i = start + 1;
  if i >= chars.len() {
    return i;
  }
  let first = chars[i];
  out.push(first);
  i += 1;
  if first.is_ascii_hexdigit() {
    let mut digits = 1;
    while digits < 6 && i < chars.len() && chars[i].is_ascii_hexdigit() {
      out.push(chars[i]);
      i += 1;
      digits += 1;
    }
    if i < chars.len() && chars[i].is_whitespace() {
      out.push(chars[i]);
      i += 1;
    }
  }
  i
}

/// Whether `url(` (in any letter case) opens at `i` as a whole name.
fn is_url_start(chars: &[char], i: usize) -> bool {
  let whole_name = i == 0 || !is_name_char(chars[i - 1]);
  whole_name && chars.len() >= i + 4 && chars[i..i + 4].iter().map(char::to_ascii_lowercase).eq("url(".chars())
}

fn is_name_char(c: char) -> bool {
  c.is_ascii_alphanumeric() || c == '-' || c == '_'
}

/// Copies the `url(...)` that opens at `start` through its closing parenthesis, keeping every byte, quoted text
/// included, and returns the index after it.
fn copy_url(chars: &[char], start: usize, out: &mut String) -> usize {
  let mut i = start;
  while i < chars.len() {
    let c = chars[i];
    if c == '"' || c == '\'' {
      i = copy_string(chars, i, out);
      continue;
    }
    out.push(c);
    i += 1;
    if c == ')' {
      break;
    }
  }
  i
}

#[cfg(test)]
mod tests {
  use super::minify;

  #[test]
  fn minify_drops_comments_and_spaces_no_token_needs_and_keeps_what_the_css_reads() {
    let css = r#"/* head */
.a :hover > .b,
.c {
  content: "a  b;}";
  color : red !important;
}
.\32 xl\:flex { width: calc(100% - 2px); background: url("x y.png") }
@media (min-width: 640px) {  .d{margin:0 auto}  }
@media (max-width: 1px) {
  #messages { x: y }
}
.v { --x: ; }
"#;
    assert_eq!(
      minify(css),
      r#".a :hover>.b,.c{content:"a  b;}";color :red !important;}.\32 xl\:flex{width:calc(100% - 2px);background:url("x y.png")}@media (min-width:640px){.d{margin:0 auto}}@media (max-width:1px){ #messages{x:y}}.v{--x: ;}"#
    );
  }
}
