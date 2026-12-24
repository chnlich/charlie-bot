//! Shell wildcard matching against one name.

/// Whether a shell wildcard pattern matches a whole name: `*` matches any run of characters and `?` one character.
pub(super) fn wildcard_matches(pattern: &str, name: &str) -> bool {
  let (pattern, name) = (pattern.as_bytes(), name.as_bytes());
  let (mut pattern_at, mut name_at) = (0, 0);
  let mut last_star = None;
  let mut star_name_at = 0;
  while name_at < name.len() {
    if pattern_at < pattern.len()
      && (pattern[pattern_at] == b'?' || pattern[pattern_at] == name[name_at])
    {
      pattern_at += 1;
      name_at += 1;
    } else if pattern_at < pattern.len() && pattern[pattern_at] == b'*' {
      last_star = Some(pattern_at);
      star_name_at = name_at;
      pattern_at += 1;
    } else if let Some(star) = last_star {
      pattern_at = star + 1;
      star_name_at += 1;
      name_at = star_name_at;
    } else {
      return false;
    }
  }
  pattern[pattern_at..].iter().all(|&byte| byte == b'*')
}
