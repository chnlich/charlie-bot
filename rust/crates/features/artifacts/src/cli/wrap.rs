//! Assemble a genre template around a body fragment and pre-render its math spans.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use charliebot_cli_common::exit::{CliExit, charliebot_home_or_exit};
use charliebot_core::artifact_genre::Genre;
use charliebot_core::repo_root::RepoRoot;
use charliebot_services::pages::package_directory;
use charliebot_tasks::prompts::prompt_doc_path;
use clap::{ArgAction, Args};

use crate::artifact_check::genre_value_parser;
use crate::{figure_scroll, fork_ids, table_scroll, waiting_asks};

const KATEX_CDN_URL: &str = "https://cdn.jsdelivr.net/npm/katex@0.16.21/dist/katex.min.js";

#[derive(Args)]
pub(super) struct WrapArgs {
  /// Content fragment path: the page's `<body>` content
  fragment: String,
  /// Genre whose template shells the page
  #[arg(long, value_parser = genre_value_parser())]
  genre: Genre,
  /// Assembled page path
  #[arg(long)]
  output: String,
  /// Pre-render math spans at assembly time
  #[arg(long, action = ArgAction::SetTrue)]
  math: bool,
  /// Keep math source in the assembled page
  #[arg(long = "no-math", action = ArgAction::SetTrue)]
  no_math: bool,
}

impl WrapArgs {
  fn math_enabled(&self, argv: &[OsString]) -> bool {
    let override_value = argv
      .iter()
      .filter_map(|argument| match argument.to_str() {
        Some("--math") => Some(true),
        Some("--no-math") => Some(false),
        None | Some(_) => None,
      })
      .next_back();
    override_value.unwrap_or_else(|| self.math || (!self.no_math && self.genre == Genre::Explain))
  }
}

/// The page one `artifact wrap` run writes.
pub(super) fn run(args: &WrapArgs, argv: &[OsString]) -> Result<PathBuf, CliExit> {
  let fragment_arg = PathBuf::from(&args.fragment);
  let fragment = resolve_path(&fragment_arg).map_err(|error| CliExit::error(error.to_string()))?;
  if !fragment.is_file() {
    return Err(CliExit::usage(format!("fragment not found: {}", args.fragment)));
  }
  let output_arg = PathBuf::from(&args.output);
  let output = resolve_path(&output_arg).map_err(|error| CliExit::error(error.to_string()))?;
  let home = charliebot_home_or_exit()?;
  let repo_root = RepoRoot::new(std::env::var_os(charliebot_core::repo_root::REPO_ROOT_ENV))
    .map_err(|error| CliExit::error(error.to_string()))?;
  let vendor = home.join("vendor").join("katex").join("katex.min.js");
  let node = [OsString::from("node")];
  wrap_fragment(args.genre, &fragment, &output, args.math_enabled(argv), &vendor, &repo_root, &node)
    .map_err(CliExit::error)
}

fn wrap_fragment(
  genre: Genre,
  fragment: &Path,
  output: &Path,
  math: bool,
  vendor: &Path,
  repo_root: &RepoRoot,
  node_command: &[OsString],
) -> Result<PathBuf, String> {
  let template_rel = prompt_doc_path(crate::artifact_check::genre_template(genre));
  let template_path = repo_root.served_path(&template_rel);
  let template = std::fs::read_to_string(&template_path)
    .map_err(|error| format!("could not read {template_rel}: {error}"))?;
  let fragment_bytes = std::fs::read(fragment).map_err(|error| error.to_string())?;
  let fragment_text =
    String::from_utf8(fragment_bytes).map_err(|error| format!("fragment is not UTF-8: {error}"))?;
  let body = if math {
    prerender_math(fragment, vendor, &repo_root.served_root("web"), node_command)?
  } else {
    fragment_text
  };
  let mut body = fork_ids::with_fork_ids(&body)?;
  if genre == Genre::Waiting {
    body = waiting_asks::with_waiting_asks(&body)?;
  }
  let body = table_scroll::with_table_scroll(&body)?;
  let body = figure_scroll::with_figure_scroll(&body)?;
  let assembled = charliebot_html::assemble_page(genre.as_str(), &template, &body)?;
  let parent = output.parent().expect("an absolute output path has a parent");
  std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
  std::fs::write(output, assembled).map_err(|error| error.to_string())?;
  Ok(output.to_path_buf())
}

fn prerender_math(
  fragment: &Path,
  vendor: &Path,
  repo_root: &Path,
  node_command: &[OsString],
) -> Result<String, String> {
  ensure_vendored_katex(vendor)?;
  let driver = package_directory(repo_root, crate::PACKAGE).join("prerender_math.js");
  let output = Command::new(&node_command[0])
    .args(&node_command[1..])
    .arg(driver)
    .arg(fragment)
    .arg(vendor)
    .output()
    .map_err(|error| format!("math pre-render driver could not start: {error}"))?;
  if !output.status.success() {
    let code = output.status.code().map_or_else(|| "signal".to_string(), |code| code.to_string());
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    return Err(format!("math pre-render driver failed (exit {code}): {stderr}"));
  }
  String::from_utf8(output.stdout)
    .map_err(|error| format!("math pre-render driver output is not UTF-8: {error}"))
}

fn ensure_vendored_katex(vendor: &Path) -> Result<(), String> {
  if vendor.is_file() {
    return Ok(());
  }
  let parent = vendor.parent().expect("the KaTeX vendor path has a parent");
  std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
  let fetched = Command::new("curl")
    .args(["-fsSL", "--max-time", "60", KATEX_CDN_URL])
    .output()
    .map_err(|error| katex_fetch_error(vendor, parent, &error.to_string()))?;
  if !fetched.status.success() {
    let detail = format!(
      "curl exited {}; {}",
      fetched.status.code().map_or_else(|| "by signal".to_string(), |code| code.to_string()),
      String::from_utf8_lossy(&fetched.stderr).trim()
    );
    return Err(katex_fetch_error(vendor, parent, &detail));
  }
  std::fs::write(vendor, fetched.stdout)
    .map_err(|error| katex_fetch_error(vendor, parent, &error.to_string()))
}

fn katex_fetch_error(vendor: &Path, parent: &Path, detail: &str) -> String {
  format!(
    "vendored KaTeX missing at {} and the CDN fetch failed ({detail}); place it manually:\n  mkdir -p {} && curl -fsSL {KATEX_CDN_URL} -o {}",
    vendor.display(),
    parent.display(),
    vendor.display()
  )
}

fn resolve_path(path: &Path) -> std::io::Result<PathBuf> {
  match std::fs::canonicalize(path) {
    Ok(resolved) => Ok(resolved),
    Err(_) => std::path::absolute(path),
  }
}

#[cfg(test)]
mod tests {
  use std::fs;
  use std::os::unix::fs::PermissionsExt;
  use std::path::{Path, PathBuf};

  use crate::test_support::{repo_checkout, repo_root};

  use super::*;

  const TEST_KATEX: &str = r#"module.exports = {
  renderToString(expression, options) {
    const className = options.displayMode ? "katex-display" : "katex";
    return `<span class="${className}">${expression}</span>`;
  },
};
"#;

  fn node_command(test_name: &str) -> std::io::Result<Option<Vec<OsString>>> {
    let node = executable("node")?;
    let Some(node) = node else {
      println!("skipping {test_name}: node is not installed on the build host");
      return Ok(None);
    };
    let timeout =
      executable("timeout")?.expect("the build host provides timeout for each Node-dependent test");
    Ok(Some(vec![timeout.into_os_string(), OsString::from("20s"), node.into_os_string()]))
  }

  fn executable(name: &str) -> std::io::Result<Option<PathBuf>> {
    for directory in std::env::split_paths(&std::env::var_os("PATH").expect("test runner has PATH"))
    {
      let path = directory.join(name);
      match std::fs::metadata(&path) {
        Ok(metadata) if metadata.is_file() && metadata.permissions().mode() & 0o111 != 0 => {
          return Ok(Some(path));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
      }
    }
    Ok(None)
  }

  fn vendor(home: &Path) -> PathBuf {
    let path = home.join("vendor/katex/katex.min.js");
    fs::create_dir_all(path.parent().expect("vendor has a parent")).unwrap();
    fs::write(&path, TEST_KATEX).unwrap();
    path
  }

  fn fragment(directory: &Path, contents: impl AsRef<[u8]>) -> PathBuf {
    let path = directory.join("fragment.html");
    fs::write(&path, contents).unwrap();
    path
  }

  #[test]
  #[ignore = "integration"]
  fn test_wrap_takes_head_and_style_from_the_template_and_the_body_from_the_fragment() {
    let home = tempfile::tempdir().unwrap();
    let Some(node) = node_command(
      "test_wrap_takes_head_and_style_from_the_template_and_the_body_from_the_fragment",
    )
    .unwrap() else {
      return;
    };
    let fragment = fragment(home.path(), "<div class=\"wrap\"><main><p>body text</p></main></div>");
    let output = home.path().join("page.html");
    wrap_fragment(
      Genre::Explain,
      &fragment,
      &output,
      true,
      &vendor(home.path()),
      &repo_checkout(),
      &node,
    )
    .unwrap();
    let page = fs::read_to_string(output).unwrap();
    assert!(page.starts_with("<!doctype html>"));
    assert!(page.contains("<title>CharlieBot Explain Template</title>"));
    assert!(page.contains("body text"));
    assert!(!page.contains("Why the tint ramp still took 47 minutes"));
    assert!(page.trim_end().ends_with("</html>"));
    assert_eq!(page.matches("<body>").count(), 1);
  }

  #[test]
  #[ignore = "integration"]
  fn test_driver_runs_as_a_subprocess() {
    let home = tempfile::tempdir().unwrap();
    let Some(node) = node_command("test_driver_runs_as_a_subprocess").unwrap() else {
      return;
    };
    let fragment = fragment(home.path(), "<p>$x^2$</p>");
    let rendered = prerender_math(&fragment, &vendor(home.path()), &repo_root(), &node).unwrap();
    assert!(rendered.contains("class=\"katex\""));
  }

  #[test]
  #[ignore = "integration"]
  fn test_cli_defaults_math_on_for_explain_and_off_for_other_genres() {
    let home = tempfile::tempdir().unwrap();
    let Some(node) =
      node_command("test_cli_defaults_math_on_for_explain_and_off_for_other_genres").unwrap()
    else {
      return;
    };
    let explain = WrapArgs {
      fragment: String::new(),
      genre: Genre::Explain,
      output: String::new(),
      math: false,
      no_math: false,
    };
    let sitrep = WrapArgs {
      fragment: String::new(),
      genre: Genre::Sitrep,
      output: String::new(),
      math: false,
      no_math: false,
    };
    assert!(explain.math_enabled(&[]));
    assert!(!sitrep.math_enabled(&[]));
    assert!(!explain.math_enabled(&[OsString::from("--no-math")]));
    assert!(explain.math_enabled(&[OsString::from("--math")]));
    assert!(!explain.math_enabled(&[OsString::from("--math"), OsString::from("--no-math")]));

    let source = fragment(home.path(), "<p>$$y = x$$</p>");
    let explain_output = home.path().join("explain.html");
    wrap_fragment(
      Genre::Explain,
      &source,
      &explain_output,
      explain.math_enabled(&[]),
      &vendor(home.path()),
      &repo_checkout(),
      &node,
    )
    .unwrap();
    assert!(fs::read_to_string(explain_output).unwrap().contains("class=\"katex-display\""));

    let sitrep_output = home.path().join("sitrep.html");
    wrap_fragment(
      Genre::Sitrep,
      &source,
      &sitrep_output,
      sitrep.math_enabled(&[]),
      &vendor(home.path()),
      &repo_checkout(),
      &node,
    )
    .unwrap();
    let sitrep_page = fs::read_to_string(sitrep_output).unwrap();
    assert!(!sitrep_page.contains("class=\"katex\""));
    assert!(sitrep_page.contains("$$y = x$$"));
  }

  #[test]
  #[ignore = "integration"]
  fn test_wrap_byte_gate_aborts_before_write_and_names_offsets() {
    let home = tempfile::tempdir().unwrap();
    let Some(node) =
      node_command("test_wrap_byte_gate_aborts_before_write_and_names_offsets").unwrap()
    else {
      return;
    };
    let damaged =
      "<p>前向中 TABext{out_routed} 属性。</p>\n<p>$$\u{000c}rac{\\partial L}{\\partial TABext{weights}} = 0$$</p>\n"
        .replace("TAB", "\t");
    let source = fragment(home.path(), damaged.as_bytes());
    let output = home.path().join("damaged_page.html");
    let error = wrap_fragment(
      Genre::Explain,
      &source,
      &output,
      true,
      &vendor(home.path()),
      &repo_checkout(),
      &node,
    )
    .unwrap_err();
    assert!(error.contains("0x09 at offset"), "{error}");
    assert!(error.contains("0x0c at offset"), "{error}");
    assert!(error.contains("write aborted"), "{error}");
    assert!(!output.exists());
  }

  #[test]
  #[ignore = "integration"]
  fn test_wrap_byte_gate_runs_on_the_assembled_bytes() {
    let home = tempfile::tempdir().unwrap();
    let Some(node) = node_command("test_wrap_byte_gate_runs_on_the_assembled_bytes").unwrap()
    else {
      return;
    };
    let source = fragment(home.path(), "<p>x\ty</p>");
    let output = home.path().join("page.html");
    let error = wrap_fragment(
      Genre::Explain,
      &source,
      &output,
      true,
      &vendor(home.path()),
      &repo_checkout(),
      &node,
    )
    .unwrap_err();
    let offset = error
      .split("0x09 at offset ")
      .nth(1)
      .expect("the gate names the tab offset")
      .split_whitespace()
      .next()
      .expect("the offset is a number")
      .parse::<usize>()
      .unwrap();
    assert!(offset > 5000);
    assert!(!output.exists());
  }

  #[test]
  fn test_wrap_gives_each_fork_the_id_of_its_number() {
    let home = tempfile::tempdir().unwrap();
    let source = fragment(
      home.path(),
      "<div class=\"fork\"><p class=\"q\"><span class=\"fn\">1</span> Which?</p></div>\
       <div class=\"fork resolved\"><p class=\"q\"><span class=\"fn\">2</span> Keep?</p>\
       <p class=\"resolved\">Resolved: yes.</p></div>",
    );
    let output = home.path().join("page.html");
    wrap_fragment(
      Genre::Plan,
      &source,
      &output,
      false,
      &vendor(home.path()),
      &repo_checkout(),
      &[],
    )
    .unwrap();
    let page = fs::read_to_string(output).unwrap();
    assert_eq!(page.matches("id=\"fork-").count(), 2);
    assert!(page.contains("<div class=\"fork\" id=\"fork-1\">"));
    assert!(page.contains("<div class=\"fork resolved\" id=\"fork-2\">"));
  }

  #[test]
  fn test_wrap_lists_each_open_question_of_a_waiting_page_under_the_heading() {
    let home = tempfile::tempdir().unwrap();
    let open = |number: u8, asked: &str, rec: &str| {
      format!(
        "<div class=\"fork\"><p class=\"q\"><span class=\"fn\">{number}</span> {asked}</p>\
         <p class=\"rec\">{rec}</p></div>"
      )
    };
    let body = format!(
      "<h1>Two left</h1><p>why</p>{}<div class=\"fork resolved\"><p class=\"q\"><span class=\"fn\">2</span> Old?</p>\
       <p class=\"resolved\">Resolved: yes.</p></div>{}",
      open(1, "A &lt; B?", "推荐：「做」<a class=\"lb fact\" href=\"#log\">事实 · 日志</a>"),
      open(3, "Keep?", "Recommendation: 「keep」.")
    );
    let wrap = |genre: Genre, body: &str| {
      let source = fragment(home.path(), body);
      let output = home.path().join("page.html");
      wrap_fragment(genre, &source, &output, false, &vendor(home.path()), &repo_checkout(), &[])
        .unwrap();
      fs::read_to_string(output).unwrap()
    };

    let page = wrap(Genre::Waiting, &body);
    assert!(page.contains(
      "</h1>\n<nav class=\"asks\">\n<p data-nolabel><a href=\"#fork-1\"><span class=\"an\">1</span>\
       <b>A &lt; B?</b><span class=\"ar\">推荐：「做」</span></a></p>\n<p data-nolabel><a href=\"#fork-3\">\
       <span class=\"an\">3</span><b>Keep?</b><span class=\"ar\">Recommendation: 「keep」.</span></a></p>\n</nav><p>why</p>"
    ));

    for genre in [Genre::Plan, Genre::Understanding] {
      assert!(!wrap(genre, &body).contains("<nav"), "{}", genre.as_str());
    }
    let answered = "<h1>Done</h1><div class=\"fork resolved\"><p class=\"q\"><span class=\"fn\">1</span> Old?</p>\
       <p class=\"resolved\">Resolved: yes.</p></div>";
    assert!(!wrap(Genre::Waiting, answered).contains("<nav"));
  }

  #[test]
  fn test_wrap_waiting_list_stays_in_the_column_and_reads_the_numbered_question() {
    let home = tempfile::tempdir().unwrap();
    let wrap = |body: &str| {
      let source = fragment(home.path(), body);
      let output = home.path().join("page.html");
      wrap_fragment(
        Genre::Waiting,
        &source,
        &output,
        false,
        &vendor(home.path()),
        &repo_checkout(),
        &[],
      )
      .unwrap();
      fs::read_to_string(output).unwrap()
    };
    let fork = "<div class=\"fork\"><p class=\"q\">Background.</p>\
       <p class=\"q\"><span class=\"fn\">1</span> Which?</p><p class=\"rec\">Keep.</p></div>";

    assert!(!wrap(&format!("<main>{fork}</main>")).contains("<nav"));
    assert!(
      wrap(&format!("<h1>One left</h1>{fork}"))
        .contains("<span class=\"an\">1</span><b>Which?</b>")
    );
  }

  #[test]
  fn test_wrap_gives_a_wide_figure_a_scroll_box_in_every_genre() {
    let home = tempfile::tempdir().unwrap();
    let source = fragment(home.path(), "<p><svg viewBox=\"0 0 900 90\"><text>a</text></svg></p>");
    for genre in Genre::ALL {
      let output = home.path().join(format!("{}.html", genre.as_str()));
      wrap_fragment(genre, &source, &output, false, &vendor(home.path()), &repo_checkout(), &[])
        .unwrap();
      let page = fs::read_to_string(output).unwrap();
      assert!(page.contains("<span class=\"fscroll\""), "{}", genre.as_str());
    }
  }
}
