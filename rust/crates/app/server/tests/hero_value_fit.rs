//! The hero values of the token-usage page at each window size of dev/window-sizes.json. The server runs on a mock
//! home whose usage ledger is data version 19, so the week-over-week card reads +169654.7%. Headless Chrome loads the
//! page at each size and reads every hero card's value. On the desktop layout, a value whose text fits its card's
//! content box keeps 34 px and moves nothing. A value wider than its box shrinks until its text ends inside the content
//! edge, with less than MAX_GAP to spare. The touch layouts at 1024 px and below keep their 30 px size.
//!
//! The test is `#[ignore = "integration"]`, so the rust-integration job runs it with CHARLIEBOT_TEST_CHROME_BIN set to
//! the Chrome CI finds. It panics when that variable or the server binary is missing, and it never skips.

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use charliebot_mock_home::generate::generate;
use charliebot_mock_home::usage_ledger::copy_seed_ledger;
use charliebot_mock_home::{DataVersion, Language, Shape};
use serde_json::Value;
use tempfile::Builder;

#[allow(dead_code)] // Each check uses part of the shared server and browser modules.
mod support;
use support::Server;
use support::chrome::{Browser, chrome_binary};

const ACCESS_KEY: &str = "hero-value-fit-check-key";
/// The session count and seed of the serve shape, as the usage page's other browser check uses them. The server needs a
/// session home; the usage ledger does not depend on them.
const SESSIONS: usize = 43;
const SEED: u64 = 6;
/// The ledger's data version. Versions 16, 17 and 18 read other week-over-week figures on this home.
const LEDGER_VERSION: DataVersion = DataVersion::V19;
/// The week-over-week card's value on that ledger. The fixture is the check's precondition, so a changed ledger fails
/// here.
const WEEK_OVER_WEEK: &str = "+169654.7%";
/// The CSS size of a hero value on the desktop layout, and on the touch layouts at 1024 px and below.
const DESKTOP_SIZE: f64 = 34.0;
const TOUCH_SIZE: f64 = 30.0;
/// The window sizes of dev/window-sizes.json: width, height and whether the window takes touch input.
const WINDOWS: [(u32, u32, bool); 6] = [
  (1920, 955, false),
  (2560, 955, false),
  (3840, 955, false),
  (859, 826, true),
  (954, 730, true),
  (411, 830, true),
];
/// The tolerance of a geometry comparison, in CSS pixels.
const EPSILON: f64 = 0.01;
/// The most a shrunk text may fall short of its content edge. The fit steps the size in hundredths of a pixel.
const MAX_GAP: f64 = 1.0;

/// Each hero card's value on the loaded page. `natural` holds the value's CSS font size and box height, measured with the
/// fit's custom properties cleared and restored, and its text width at 34 px (`width34`), whatever the page's current
/// size. The card's `.val` box fills its content box, so `boxLeft` and `boxRight` are the content edges.
const MEASURE: &str = r#"(() => {
  const textOf = (val) => {
    const range = document.createRange();
    range.selectNodeContents(val);
    return range.getBoundingClientRect();
  };
  const cssSize = (val) => {
    const applied = [val.style.getPropertyValue('--val-size'), val.style.getPropertyValue('--val-line')];
    val.style.removeProperty('--val-size');
    val.style.removeProperty('--val-line');
    const natural = {
      fontSize: parseFloat(getComputedStyle(val).fontSize),
      height: val.getBoundingClientRect().height,
    };
    const inlineSize = val.style.fontSize;
    val.style.fontSize = '34px';
    natural.width34 = textOf(val).width;
    val.style.fontSize = inlineSize;
    if (applied[0]) val.style.setProperty('--val-size', applied[0]);
    if (applied[1]) val.style.setProperty('--val-line', applied[1]);
    return natural;
  };
  return [...document.querySelectorAll('.heroCard')].map((card) => {
    const val = card.querySelector('.val');
    const box = val.getBoundingClientRect();
    const text = textOf(val);
    return {
      label: card.querySelector('.lab').textContent.trim(),
      value: val.textContent.trim(),
      fontSize: parseFloat(getComputedStyle(val).fontSize),
      height: box.height,
      boxLeft: box.left,
      boxRight: box.right,
      boxWidth: box.width,
      textRight: text.right,
      textWidth: text.width,
      natural: cssSize(val),
    };
  });
})()"#;

/// The failures of one hero card at one window size, and the card's row for the report. A card whose value fits its box
/// keeps the CSS size. A wider value shrinks until its text ends inside the content edge, and no further than that. On a
/// touch window the value keeps the touch size, and no fit applies.
fn card_failures(card: &Value, window: &str, touch: bool) -> Vec<String> {
  let measure = |key: &str| card[key].as_f64().expect("the card's measure is a number");
  let natural =
    |key: &str| card["natural"][key].as_f64().expect("the card's CSS measure is a number");
  let label = card["label"].as_str().unwrap_or_default();
  let value = card["value"].as_str().unwrap_or_default();
  let name = format!("{window} {label} {value:?}");
  let right_gap = measure("boxRight") - measure("textRight");
  let height_change = measure("height") - natural("height");
  println!(
    "| {window} | {label} | {value} | {:.2} | {:.2} | {:.2} | {right_gap:.2} | {height_change:.2} |",
    measure("fontSize"),
    natural("width34"),
    measure("boxWidth"),
  );
  let css = if touch { TOUCH_SIZE } else { DESKTOP_SIZE };
  let mut failures = Vec::new();
  if (natural("fontSize") - css).abs() > EPSILON {
    failures.push(format!("{name}: the CSS size is {:.2} px, not {css} px", natural("fontSize")));
  }
  if height_change.abs() > EPSILON {
    failures.push(format!(
      "{name}: the value's box is {:.2} px high, not its CSS height {:.2} px",
      measure("height"),
      natural("height"),
    ));
  }
  if touch {
    if (measure("fontSize") - css).abs() > EPSILON {
      failures
        .push(format!("{name}: the touch value shows {:.2} px, not {css} px", measure("fontSize")));
    }
  } else if natural("width34") <= measure("boxWidth") + EPSILON {
    if (measure("fontSize") - DESKTOP_SIZE).abs() > EPSILON {
      failures.push(format!(
        "{name}: fits its box at {DESKTOP_SIZE} px but shows {:.2} px",
        measure("fontSize")
      ));
    }
  } else {
    if right_gap < -EPSILON {
      failures.push(format!("{name}: its text ends {:.2} px past the content edge", -right_gap));
    }
    if right_gap > MAX_GAP {
      failures.push(format!(
        "{name}: shrinks further than needed, {right_gap:.2} px short of the content edge"
      ));
    }
    if measure("fontSize") >= DESKTOP_SIZE {
      failures.push(format!("{name}: overflows its box at {DESKTOP_SIZE} px and was not shrunk"));
    }
  }
  failures
}

#[test]
#[ignore = "integration"]
fn each_hero_value_keeps_34_px_when_it_fits_and_shrinks_only_when_it_overflows() {
  let chrome = chrome_binary();
  let server_bin = PathBuf::from(env!("CARGO_BIN_EXE_charliebot-server"));
  assert!(server_bin.is_file(), "the server binary is missing: {}", server_bin.display());
  let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../..");
  let root = Builder::new()
    .prefix("hero-value-fit-")
    .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
    .expect("the test directory is created");
  let home = root.path().join("home");
  fs::create_dir_all(&home).expect("the server home is created");
  generate(
    &home.join("sessions"),
    SESSIONS,
    SEED,
    Shape::ServeTaskTree,
    Language::English,
    LEDGER_VERSION,
  )
  .expect("the mock home is generated");
  let ledger = home.join("usage").join("ledger.sqlite3");
  fs::create_dir_all(ledger.parent().expect("the ledger has a directory"))
    .expect("the usage directory is created");
  copy_seed_ledger(&home.join("sessions"), &ledger).expect("the usage ledger is copied");
  fs::write(home.join("credentials.yaml"), format!("charliebot:\n  access_key: {ACCESS_KEY}\n"))
    .expect("the credentials are written");
  let server = Server::start(
    root.path(),
    &home,
    &root.path().join("server.log"),
    &server_bin,
    &repo_root,
    &[],
  );

  println!(
    "| window | card | value | font px | text px at 34 px | box px | right gap px | height change px |"
  );
  println!("|---|---|---|---|---|---|---|---|");
  let mut failures = Vec::new();
  for (width, height, touch) in WINDOWS {
    let window = format!("{width}x{height}");
    // Each window has its own Chrome profile, so a window's profile never carries another window's state.
    let dir = root.path().join(&window);
    fs::create_dir_all(&dir).expect("the window's directory is created");
    let mut browser = Browser::launch(&chrome, &dir, width, height, touch);
    browser.open(&server.base(), "/token-usage", ACCESS_KEY);
    // The hero cards lie in a closed section. Opening it lays them out, and the fit's resize observer then runs.
    browser.evaluate("document.getElementById('all-figures').open = true");
    std::thread::sleep(Duration::from_millis(500));
    let measured = browser.evaluate(MEASURE);
    let cards = measured.as_array().expect("the page's hero cards are read as a list");
    assert_eq!(cards.len(), 5, "{window} shows {} hero cards: {measured}", cards.len());
    assert_eq!(
      cards[3]["value"].as_str(),
      Some(WEEK_OVER_WEEK),
      "{window}: the week-over-week card is not the fixture's figure: {measured}"
    );
    for card in cards {
      failures.extend(card_failures(card, &window, touch));
    }
  }
  assert!(
    failures.is_empty(),
    "{} check(s) fail the fit:\n{}",
    failures.len(),
    failures.join("\n")
  );
}
