//! A JSON body's bytes as UTF-8. Python's `json.loads` reads a bytes body in the codec its first bytes name: a
//! UTF-32 or UTF-16 byte-order mark, or the NUL pattern that UTF-32 and UTF-16 text starts with, and UTF-8
//! otherwise. The routes' body reader decodes a UTF-16 or UTF-32 body here, so a client that sends one keeps its
//! answer. A UTF-8 body passes through unchanged, and a UTF-8 byte-order mark is left for the JSON parser to refuse,
//! as before.

use std::borrow::Cow;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Endian {
  Little,
  Big,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Codec {
  Utf8,
  Utf16 { endian: Endian, skip: usize },
  Utf32 { endian: Endian, skip: usize },
}

/// The body as UTF-8 bytes. A UTF-16 or UTF-32 body that is not well formed answers an error that names its codec.
pub fn utf8_body(body: &[u8]) -> Result<Cow<'_, [u8]>, String> {
  match detect_codec(body) {
    Codec::Utf8 => Ok(Cow::Borrowed(body)),
    Codec::Utf16 { endian, skip } => {
      utf16_text(&body[skip..], endian).map(|text| Cow::Owned(text.into_bytes()))
    }
    Codec::Utf32 { endian, skip } => {
      utf32_text(&body[skip..], endian).map(|text| Cow::Owned(text.into_bytes()))
    }
  }
}

fn detect_codec(body: &[u8]) -> Codec {
  if body.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
    return Codec::Utf32 { endian: Endian::Big, skip: 4 };
  }
  if body.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) {
    return Codec::Utf32 { endian: Endian::Little, skip: 4 };
  }
  if body.starts_with(&[0xFE, 0xFF]) {
    return Codec::Utf16 { endian: Endian::Big, skip: 2 };
  }
  if body.starts_with(&[0xFF, 0xFE]) {
    return Codec::Utf16 { endian: Endian::Little, skip: 2 };
  }
  if body.len() >= 4 {
    if body[0] == 0 {
      return if body[1] != 0 {
        Codec::Utf16 { endian: Endian::Big, skip: 0 }
      } else {
        Codec::Utf32 { endian: Endian::Big, skip: 0 }
      };
    }
    if body[1] == 0 {
      return if body[2] != 0 || body[3] != 0 {
        Codec::Utf16 { endian: Endian::Little, skip: 0 }
      } else {
        Codec::Utf32 { endian: Endian::Little, skip: 0 }
      };
    }
  } else if body.len() == 2 {
    if body[0] == 0 {
      return Codec::Utf16 { endian: Endian::Big, skip: 0 };
    }
    if body[1] == 0 {
      return Codec::Utf16 { endian: Endian::Little, skip: 0 };
    }
  }
  Codec::Utf8
}

fn utf16_text(body: &[u8], endian: Endian) -> Result<String, String> {
  let codec = match endian {
    Endian::Little => "utf-16-le",
    Endian::Big => "utf-16-be",
  };
  if !body.len().is_multiple_of(2) {
    return Err(format!("'{codec}' codec can't decode the last byte: truncated data"));
  }
  let units = body.as_chunks::<2>().0.iter().map(|pair| match endian {
    Endian::Little => u16::from_le_bytes(*pair),
    Endian::Big => u16::from_be_bytes(*pair),
  });
  char::decode_utf16(units).collect::<Result<String, _>>().map_err(|error| {
    format!("'{codec}' codec can't decode: unpaired surrogate U+{:04X}", error.unpaired_surrogate())
  })
}

fn utf32_text(body: &[u8], endian: Endian) -> Result<String, String> {
  let codec = match endian {
    Endian::Little => "utf-32-le",
    Endian::Big => "utf-32-be",
  };
  if !body.len().is_multiple_of(4) {
    return Err(format!("'{codec}' codec can't decode the last bytes: truncated data"));
  }
  body
    .as_chunks::<4>()
    .0
    .iter()
    .map(|quad| {
      let code = match endian {
        Endian::Little => u32::from_le_bytes(*quad),
        Endian::Big => u32::from_be_bytes(*quad),
      };
      char::from_u32(code).ok_or_else(|| {
        format!("'{codec}' codec can't decode: code point U+{code:04X} out of range")
      })
    })
    .collect()
}

#[cfg(test)]
mod tests {
  use std::borrow::Cow;

  use super::utf8_body;

  fn utf16le_with_bom(text: &str) -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xFE];
    for unit in text.encode_utf16() {
      bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
  }

  #[test]
  fn a_utf8_body_passes_through_unchanged() {
    assert!(matches!(utf8_body(b"{}"), Ok(Cow::Borrowed(b"{}"))));
    assert!(matches!(utf8_body(b"\xEF\xBB\xBF{}"), Ok(Cow::Borrowed(_))));
  }

  #[test]
  fn a_utf16_body_with_a_byte_order_mark_decodes_to_utf8() {
    assert_eq!(
      utf8_body(&utf16le_with_bom("{\"a\":\"\u{1F600}\"}")).unwrap().as_ref(),
      "{\"a\":\"\u{1F600}\"}".as_bytes()
    );
  }

  #[test]
  fn a_utf16_body_without_a_byte_order_mark_reads_its_nul_pattern() {
    assert_eq!(utf8_body(&[0x00, 0x7B, 0x00, 0x7D]).unwrap().as_ref(), b"{}");
    assert_eq!(utf8_body(&[0x7B, 0x00, 0x7D, 0x00]).unwrap().as_ref(), b"{}");
  }

  #[test]
  fn a_utf32_body_decodes_to_utf8() {
    let mut bytes = vec![0xFF, 0xFE, 0x00, 0x00];
    for code in "{}".chars() {
      bytes.extend_from_slice(&(code as u32).to_le_bytes());
    }
    assert_eq!(utf8_body(&bytes).unwrap().as_ref(), b"{}");
  }

  #[test]
  fn a_malformed_utf16_body_names_its_codec() {
    let odd = utf8_body(&[0xFF, 0xFE, 0x7B]).unwrap_err();
    assert!(odd.contains("utf-16-le"), "{odd}");
    let lone = utf8_body(&[0xFF, 0xFE, 0x00, 0xD8]).unwrap_err();
    assert!(lone.contains("unpaired surrogate U+D800"), "{lone}");
  }
}
