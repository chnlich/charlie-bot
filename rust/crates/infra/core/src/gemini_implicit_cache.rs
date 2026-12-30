//! Gemini 4's implicit cache writes, as the usage ledger records them.
//!
//! Gemini 4 caches a prompt implicitly, so the API reports no cache-write count for it. From 2027-01-12 Google
//! bills the uncached input of a cached prompt at 1.25 times the input rate. The ledger keeps that input as the
//! request's cache write, which the price table charges at the cache-write rate. Before that day the ledger keeps the
//! input as fresh input, so every row written before it reads as it did.

use jiff::Timestamp;

use crate::model_id;

/// The first instant Google bills an implicit cache write: 2027-01-12T00:00:00Z.
const IMPLICIT_CACHE_WRITE_FROM: Timestamp = Timestamp::constant(1_799_712_000, 0);

/// The shortest prompt, in tokens, that Google's implicit cache stores for a Gemini 4 request.
const IMPLICIT_CACHE_MIN_PROMPT_TOKENS: i64 = 4096;

/// Whether `model` is a Gemini 4 model, by its ledger name or by an alias of one such as `gemini-4-neon-high`.
pub fn is_gemini_4(model: &str) -> bool {
  model_id::family(Some(model)) == "gemini" && model.split('-').nth(1) == Some("4")
}

/// The ledger's `(in_fresh, cache_write)` for one request with the counts `in_fresh`, `cache_write` and `cache_read`.
/// A request that reports a cache write keeps its counts. Otherwise a Gemini 4 request at or after the cutover whose
/// prompt (`in_fresh + cache_read`) is at least 4096 tokens moves its uncached input into `cache_write`.
///
/// `ts` is the request's ledger time as RFC 3339 text. It is read only for a request that needs the cutover test, and
/// a time that does not parse then fails.
pub fn implicit_cache_split(
  model: &str,
  ts: &str,
  in_fresh: i64,
  cache_write: i64,
  cache_read: i64,
) -> Result<(i64, i64), jiff::Error> {
  let needs_cutover_test = is_gemini_4(model)
    && cache_write == 0
    && in_fresh + cache_read >= IMPLICIT_CACHE_MIN_PROMPT_TOKENS;
  if !needs_cutover_test {
    return Ok((in_fresh, cache_write));
  }
  let time: Timestamp = ts.parse()?;
  if time < IMPLICIT_CACHE_WRITE_FROM { Ok((in_fresh, cache_write)) } else { Ok((0, in_fresh)) }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_cutover_is_2027_01_12_utc() {
    let utc: Timestamp = "2027-01-12T00:00:00Z".parse().unwrap();
    assert_eq!(IMPLICIT_CACHE_WRITE_FROM, utc);
  }

  #[test]
  fn a_request_before_the_cutover_keeps_its_input_as_fresh() {
    let split =
      implicit_cache_split("gemini-4-neon", "2027-01-11T23:59:59.999Z", 10_000, 0, 0).unwrap();
    assert_eq!(split, (10_000, 0));
  }

  #[test]
  fn a_request_at_the_cutover_with_a_short_prompt_keeps_its_input_as_fresh() {
    // 1,000 uncached and 3,095 cached tokens make 4,095: under the floor.
    let split =
      implicit_cache_split("gemini-4-neon", "2027-01-12T00:00:00Z", 1_000, 0, 3_095).unwrap();
    assert_eq!(split, (1_000, 0));
  }

  #[test]
  fn a_request_at_the_cutover_with_a_cacheable_prompt_writes_its_input_to_cache() {
    // 1,000 uncached and 3,096 cached tokens make 4,096: at the floor, so the uncached input is the cache write.
    let split =
      implicit_cache_split("gemini-4-hydrogen", "2027-01-12T00:00:00Z", 1_000, 0, 3_096).unwrap();
    assert_eq!(split, (0, 1_000));
  }

  #[test]
  fn an_explicit_cache_write_is_recorded_as_reported() {
    let split =
      implicit_cache_split("gemini-4-carbon", "2027-02-01T00:00:00Z", 5_000, 2_000, 9_000).unwrap();
    assert_eq!(split, (5_000, 2_000));
  }

  #[test]
  fn a_model_that_is_not_gemini_4_keeps_its_counts() {
    let split =
      implicit_cache_split("gemini-3.8-flash", "2027-02-01T00:00:00Z", 10_000, 0, 0).unwrap();
    assert_eq!(split, (10_000, 0));
  }

  #[test]
  fn an_alias_of_a_gemini_4_model_classifies_like_its_row() {
    let split =
      implicit_cache_split("gemini-4-neon-high", "2027-01-12T00:00:00Z", 5_000, 0, 0).unwrap();
    assert_eq!(split, (0, 5_000));
  }

  #[test]
  fn helium_keeps_fresh_input_after_the_gemini_4_cutover() {
    for model in ["gemini-helium", "gemini-helium-medium", "gemini-helium-high"] {
      for ts in ["2027-01-12T00:00:00Z", "2027-02-01T00:00:00Z"] {
        assert_eq!(implicit_cache_split(model, ts, 5_000, 0, 0).unwrap(), (5_000, 0), "{model}");
      }
    }
  }

  #[test]
  fn a_cacheable_request_with_no_usable_time_is_an_error_and_a_short_one_needs_no_time() {
    assert!(implicit_cache_split("gemini-4-neon", "", 5_000, 0, 0).is_err());
    assert_eq!(implicit_cache_split("gemini-4-neon", "", 100, 0, 0).unwrap(), (100, 0));
  }
}
