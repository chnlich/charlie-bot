//! The HTML fragment of `charliebot artifact chart`: one style element and one figure whose radio buttons and CSS
//! alone select what shows. `style` also gives `artifact check` the exact bytes it accepts for a figure's style.

use charliebot_html::dom::{Element, element_text, find};
use sha2::{Digest, Sha256};

use crate::chart_stats::{self, BINS, Distribution, Group, MAX_GROUPS, Rows, Spec, quantile};
use crate::chart_words::{RowsCount, Words};

/// The class of the figure element.
pub(crate) const FIGURE_CLASS: &str = "switch-chart";
/// The figure attribute that holds the numbers its style is made from: groupings, values and views.
const SHAPE_ATTRIBUTE: &str = "data-chart";
const ID_PREFIX: &str = "sc-";
const ID_HEX: usize = 12;
/// The most selector buttons of one kind a figure's style is made for.
const MAX_OPTIONS: usize = 64;
const HUES: [&str; MAX_GROUPS] =
  ["#257de0", "#f47230", "#00b894", "#f2a600", "#ee7fac", "#008a17", "#6a4ce2", "#ec4647"];
const TOTAL_HUE: &str = "transparent";
/// The view classes, one letter each: histogram, cumulative distribution, compare groups.
const VIEWS: [&str; 3] = ["h", "c", "b"];

/// The figure's style, with `#U` standing for the figure's id. Table and svg rules override what the page templates
/// set on those elements.
const STYLE: &str = "\
#U{margin:22px 0 6px;border:1px solid #d9dfe6;border-radius:10px;padding:14px;background:#fff;color:#191919}
#U .sel{display:flex;flex-wrap:wrap;gap:6px;align-items:center;margin:0 0 8px;font-size:14px}#U .sel>span{color:#666;margin-right:4px}
#U .sel label{position:relative}#U .sel input{position:absolute;opacity:0;width:1px;height:1px}#U .sel em{display:block;font-style:normal;border:1px solid #c2c2c2;border-radius:999px;padding:5px 12px;cursor:pointer}
#U .sel input:checked+em{background:#1b64be;border-color:#1b64be;color:#fff}#U .sel input:focus-visible+em{outline:2px solid #257de0;outline-offset:2px}
#U .pop,#U .cnt{margin:8px 0 0;font-size:14px}#U .yl,#U .xl{color:#666;font-size:12px;margin:8px 0 4px}#U .xl{text-align:center;margin-top:24px}
#U .plot{position:relative;height:260px;margin:8px 12px 0 48px;border-bottom:1px solid #c2c2c2}#U .plot svg{position:absolute;inset:0;width:100%;height:100%;margin:0;overflow:visible}
#U .plot path{stroke-width:2;vector-effect:non-scaling-stroke;stroke-linejoin:round}#U .hit rect{fill:transparent}#U .hit rect:hover{fill:#19191914}
#U .gl{font-size:13px;margin:10px 0 0}#U .sm .plot{height:64px;margin-top:4px}#U .sm:not(.last) .tx{display:none}
#U .gx{position:absolute;top:0;bottom:0;border-left:1px solid #f1f1f1}#U .gy{position:absolute;left:0;right:0;border-top:1px solid #e7e7e7}
#U .tx,#U .ty{position:absolute;white-space:nowrap;font-style:normal;font-weight:400;font-size:12px;color:#666;font-variant-numeric:tabular-nums}#U .tx{top:calc(100% + 4px);transform:translateX(-50%)}#U .ty{right:calc(100% + 6px);transform:translateY(50%)}
#U .two{display:flex;flex-wrap:wrap;gap:8px 28px}#U .bars{flex:1 1 300px;min-width:0}#U .br{display:flex;align-items:center;gap:8px;font-size:13px;margin:6px 0}#U .br span{flex:0 0 38%;overflow-wrap:anywhere}#U .br i{flex:1;height:14px}#U .br u{display:block;height:100%;border-radius:0 4px 4px 0;min-width:2px}#U .br b{flex:0 0 52px;white-space:nowrap;font-variant-numeric:tabular-nums}
#U .t{overflow-x:auto;margin-top:12px}#U table{border-collapse:collapse;width:100%;margin:0;font-size:13px;font-variant-numeric:tabular-nums}#U th,#U td{text-align:right;vertical-align:middle;padding:5px 8px;border:0;border-bottom:1px solid #e7e7e7;background:none;color:inherit;white-space:nowrap}#U :is(th,td):first-child{text-align:left}#U .tot td{font-weight:600}
#U s{display:inline-block;width:10px;height:10px;border-radius:2px;margin-right:6px}
#U figcaption{margin-top:10px;text-align:right}
";

/// The style of a figure with these numbers of groupings, values and views.
fn style(id: &str, groupings: usize, values: usize, views: usize) -> String {
  let mut hidden =
    (0..groupings).map(|i| format!("#U:has(input.g{i}:checked) .p:not(.g{i})")).collect::<Vec<_>>();
  if values > 1 {
    hidden.extend((0..values).map(|i| format!("#U:has(input.v{i}:checked) .p:not(.v{i})")));
  }
  if views > 1 {
    hidden.extend(
      VIEWS.iter().map(|v| format!("#U:has(input.f{v}:checked) .p:is(.fh,.fc,.fb):not(.f{v})")),
    );
  }
  format!("{}{{display:none}}\n{STYLE}", hidden.join(",")).replace("#U", &format!("#{id}"))
}

/// The style the command writes for this figure element, or `None` when its attributes are not the command's.
fn expected_style(figure: &Element) -> Option<String> {
  let attribute = |name: &str| figure.attrs.get(name).and_then(Option::as_deref);
  let id = attribute("id")?;
  let hex = id.strip_prefix(ID_PREFIX)?;
  if hex.len() != ID_HEX || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
    return None;
  }
  let shape = attribute(SHAPE_ATTRIBUTE)?
    .split(' ')
    .map(str::parse)
    .collect::<Result<Vec<usize>, _>>()
    .ok()?;
  match shape[..] {
    [groupings, values, views]
      if groupings <= MAX_OPTIONS && values <= MAX_OPTIONS && (views == 1 || views == 3) =>
    {
      Some(style(id, groupings, values, views))
    }
    _ => None,
  }
}

/// Whether the element sits in a figure that the command wrote.
pub(crate) fn in_figure(nodes: &[Element], index: usize) -> bool {
  let mut current = nodes[index].parent;
  while let Some(position) = current {
    let node = &nodes[position];
    if node.classes.contains(FIGURE_CLASS) && expected_style(node).is_some() {
      return true;
    }
    current = node.parent;
  }
  false
}

/// The page's style blocks without the unchanged style of each chart figure.
pub(crate) fn other_styles(nodes: &[Element]) -> Vec<String> {
  let mut styles = find(nodes, 0, "style", &[])
    .into_iter()
    .map(|style| element_text(nodes, style))
    .collect::<Vec<_>>();
  for figure in find(nodes, 0, "figure", &[FIGURE_CLASS]) {
    let Some(expected) = expected_style(&nodes[figure]) else { continue };
    if let Some(found) = styles.iter().position(|text| *text == expected) {
      styles.remove(found);
    }
  }
  styles
}

/// What the figure is made from.
pub(crate) struct Request<'a> {
  pub rows: &'a Rows,
  pub values: &'a [Spec],
  pub groupings: &'a [Spec],
  pub population: &'a str,
  /// The rows file's name, without its directory.
  pub file_name: &'a str,
  /// The rows file's text, which the figure's id is taken from.
  pub source: &'a str,
}

/// Escapes text for element content and quoted attributes. Control characters become spaces, so the fragment passes
/// the page's byte check, and `$` is written as a reference, so `artifact wrap` reads no math in it.
fn escape(text: &str) -> String {
  let mut escaped = String::with_capacity(text.len());
  for character in text.chars() {
    match character {
      '&' => escaped.push_str("&amp;"),
      '<' => escaped.push_str("&lt;"),
      '>' => escaped.push_str("&gt;"),
      '"' => escaped.push_str("&quot;"),
      '\'' => escaped.push_str("&#x27;"),
      '$' => escaped.push_str("&#36;"),
      other if other.is_control() => escaped.push(' '),
      other => escaped.push(other),
    }
  }
  escaped
}

/// An integer with thousands separators.
fn grouped(number: u64) -> String {
  let digits = number.to_string();
  let mut out = String::new();
  for (index, digit) in digits.chars().enumerate() {
    if index > 0 && (digits.len() - index).is_multiple_of(3) {
      out.push(',');
    }
    out.push(digit);
  }
  out
}

/// `value` rounded to `digits` significant digits, in its shortest decimal form.
fn significant(value: f64, digits: usize) -> String {
  let rounded: f64 =
    format!("{value:.*e}", digits - 1).parse().expect("a formatted float parses back");
  rounded.to_string()
}

fn number(value: f64) -> String {
  let size = value.abs();
  if size >= 1000.0 {
    let sign = if value < 0.0 { "-" } else { "" };
    format!("{sign}{}", grouped(size.round() as u64))
  } else if size >= 1.0 {
    format!("{value:.1}")
  } else if value == 0.0 {
    "0".to_owned()
  } else {
    significant(value, 3)
  }
}

fn percent(share: f64) -> String {
  if share >= 0.001 || share == 0.0 {
    format!("{:.1}%", 100.0 * share)
  } else {
    format!("{:.2}%", 100.0 * share)
  }
}

/// Round tick values inside `lo..=hi`: 1-2-5 per decade on a log axis, else at most seven even steps.
fn ticks(lo: f64, hi: f64, log: bool) -> Vec<f64> {
  if log {
    return (lo.log10().floor() as i32..=hi.log10().ceil() as i32)
      .flat_map(|decade| [1.0, 2.0, 5.0].map(|step| step * 10f64.powi(decade)))
      .filter(|&tick| lo <= tick && tick <= hi * 1.0001)
      .collect();
  }
  let span = hi - lo;
  let base = 10f64.powf((span / 4.0).log10().floor());
  let step = [1.0, 2.0, 5.0, 10.0]
    .map(|m| base * m)
    .into_iter()
    .find(|step| span / step <= 6.0)
    .unwrap_or(base * 10.0);
  let first = (lo / step).ceil();
  (0..)
    .map(|index| (first + f64::from(index)) * step)
    .take_while(|&tick| tick <= hi + step * 1e-6)
    .collect()
}

/// One plot: grid lines and tick labels in HTML, the series and the hover targets in a stretched svg.
fn plot(
  label: &str,
  paths: &[(String, &str)],
  y_ticks: &[(f64, String)],
  x_ticks: &[(f64, String)],
  tips: &[String],
  fill: bool,
) -> String {
  let mut grid = String::new();
  for (x, text) in x_ticks {
    grid.push_str(&format!(
      "<i class=\"gx\" style=\"left:{x:.2}%\"></i><b class=\"tx\" style=\"left:{x:.2}%\">{}</b>",
      escape(text)
    ));
  }
  for (y, text) in y_ticks {
    grid.push_str(&format!(
      "<i class=\"gy\" style=\"bottom:{y:.2}%\"></i><b class=\"ty\" style=\"bottom:{y:.2}%\">{}</b>",
      escape(text)
    ));
  }
  let series = paths
    .iter()
    .map(|(d, hue)| {
      let filled = if fill { format!("{hue}33") } else { "none".to_owned() };
      format!("<path d=\"{d}\" fill=\"{filled}\" stroke=\"{hue}\"/>")
    })
    .collect::<String>();
  let width = 100.0 / BINS as f64;
  // Each tip arrives escaped; its line breaks stay, and the tooltip shows them.
  let hits = tips
    .iter()
    .enumerate()
    .map(|(bin, tip)| {
      format!(
        "<rect x=\"{:.2}\" y=\"0\" width=\"{width:.2}\" height=\"100\"><title>{tip}</title></rect>",
        bin as f64 * width
      )
    })
    .collect::<String>();
  format!(
    "<div class=\"plot\">{grid}<svg viewBox=\"0 0 100 100\" preserveAspectRatio=\"none\" role=\"img\" \
     aria-label=\"{}\">{series}<g class=\"hit\">{hits}</g></svg></div>",
    escape(label)
  )
}

fn bar(name: &str, value: f64, largest: f64, hue: &str) -> String {
  format!(
    "<div class=\"br\"><span>{}</span><i><u style=\"width:{:.1}%;background:{hue}\"></u></i><b>{}</b></div>",
    escape(name),
    (100.0 * value / largest).max(0.0),
    number(value)
  )
}

/// The largest positive value, the full width of a set of bars.
fn full_width(values: impl Iterator<Item = f64>) -> f64 {
  let largest = values.fold(0.0, f64::max);
  if largest > 0.0 { largest } else { 1.0 }
}

/// The three parts of the figure that follow the selectors: count texts, figures and tables.
#[derive(Default)]
struct Parts {
  counts: String,
  figures: String,
  tables: String,
}

impl Parts {
  fn count(&mut self, class: &str, text: &str) {
    self.counts.push_str(&format!("<div class=\"{class} cnt\">{}</div>\n", escape(text)));
  }

  fn table(&mut self, class: &str, head: &[String], body: &str) {
    let head = head.iter().map(|cell| format!("<th>{}</th>", escape(cell))).collect::<String>();
    self
      .tables
      .push_str(&format!("<div class=\"{class} t\"><table><tr>{head}</tr>{body}</table></div>\n"));
  }
}

/// The figure of a file with one row per group: one bar per row.
fn single_rows(words: Words, request: &Request<'_>, parts: &mut Parts) {
  let rows = request.rows;
  for (v, value) in request.values.iter().enumerate() {
    for (g, grouping) in request.groupings.iter().enumerate() {
      let class = format!("p v{v} g{g}");
      let drawn = (0..rows.len)
        .filter_map(|row| {
          rows.values[v][row].map(|x| {
            (words.key(&rows.keys[g][row]), x, rows.counts.as_ref().map(|counts| counts[row]))
          })
        })
        .collect::<Vec<_>>();
      let blank = rows.len - drawn.len();
      let largest = full_width(drawn.iter().map(|&(_, x, _)| x));
      let bars =
        drawn.iter().map(|(name, x, _)| bar(name, *x, largest, HUES[0])).collect::<String>();
      parts.figures.push_str(&format!(
        "<div class=\"{class} fb\"><div class=\"yl\">{}</div>{bars}</div>\n",
        escape(&value.label)
      ));
      let samples =
        rows.counts.as_ref().map(|_| drawn.iter().filter_map(|&(_, _, n)| n).sum::<u64>());
      let mut body = drawn
        .iter()
        .map(|(name, x, n)| {
          let n_cell = n.map(|n| format!("<td>{}</td>", grouped(n))).unwrap_or_default();
          let few = n.map_or("", |n| words.few(n));
          format!("<tr><td>{}{few}</td>{n_cell}<td>{}</td></tr>", escape(name), number(*x))
        })
        .collect::<String>();
      if let Some(samples) = samples {
        body.push_str(&format!(
          "<tr class=\"tot\"><td>{}</td><td>{}</td><td></td></tr>",
          words.total(),
          grouped(samples)
        ));
      }
      let mut head = vec![grouping.label.clone()];
      if samples.is_some() {
        head.push(words.sample_count().to_owned());
      }
      head.push(value.label.clone());
      parts.table(&class, &head, &body);

      let text = words.single_count(
        &grouped(drawn.len() as u64),
        samples.map(grouped).as_deref(),
        &grouped(rows.len as u64),
        (blank > 0).then(|| grouped(blank as u64)).as_deref(),
      );
      parts.count(&class, &text);
    }
  }
}

/// The histogram view: one plot, or one small plot per group on the same vertical scale.
fn histogram(
  words: Words,
  found: &Distribution,
  groups: &[Group],
  x_ticks: &[(f64, String)],
) -> String {
  let axis = &found.axis;
  let top = groups
    .iter()
    .map(|group| group.bins.iter().copied().max().unwrap_or(0) as f64 / group.len() as f64)
    .fold(0.0, f64::max);
  let top = if top > 0.0 { top } else { 1.0 };
  let height = top * 1.08;
  let many = groups.len() > 1;
  let mut y_values = ticks(0.0, height, false);
  if many {
    // A small plot has room for its lowest and highest tick.
    y_values = y_values.iter().copied().step_by((y_values.len() - 1).max(1)).collect();
  }
  let y_ticks = y_values.iter().map(|&t| (100.0 * t / height, percent(t))).collect::<Vec<_>>();
  let width = 100.0 / BINS as f64;
  let mut out = String::new();
  for (j, group) in groups.iter().enumerate() {
    let name = words.name(group);
    let n = group.len() as f64;
    let mut d = "M0 100".to_owned();
    let mut tips = Vec::with_capacity(BINS);
    for (bin, &count) in group.bins.iter().enumerate() {
      let y = 100.0 - 100.0 * count as f64 / n / height;
      d.push_str(&format!("V{y:.2}H{:.2}", width * (bin + 1) as f64));
      tips.push(format!(
        "{}–{}\n{}: {} (n={})",
        number(axis.edge(bin)),
        number(axis.edge(bin + 1)),
        escape(&name),
        percent(count as f64 / n),
        grouped(count as u64)
      ));
    }
    d.push_str("V100");
    let hue = HUES[j];
    let few = words.few(group.len() as u64);
    if many || !few.is_empty() {
      out.push_str(&format!(
        "<div class=\"gl\"><s style=\"background:{hue}\"></s>{} · n={}{few}</div>",
        escape(&name),
        grouped(group.len() as u64)
      ));
    }
    let size = if many { "sm" } else { "lg" };
    let last = if j == groups.len() - 1 { " last" } else { "" };
    let label = format!("{name}: {}", words.histogram());
    out.push_str(&format!(
      "<div class=\"{size}{last}\">{}</div>",
      plot(&label, &[(d, hue)], &y_ticks, x_ticks, &tips, true)
    ));
  }
  out
}

/// The cumulative view: one line per group on one plot.
fn cumulative(
  words: Words,
  label: &str,
  found: &Distribution,
  groups: &[Group],
  x_ticks: &[(f64, String)],
) -> String {
  let width = 100.0 / BINS as f64;
  let mut reached = groups.iter().map(|group| group.below).collect::<Vec<_>>();
  let share = |count: usize, group: &Group| count as f64 / group.len() as f64;
  let mut paths = groups
    .iter()
    .zip(&reached)
    .map(|(group, &below)| format!("M0 {:.2}", 100.0 - 100.0 * share(below, group)))
    .collect::<Vec<_>>();
  let mut tips = Vec::with_capacity(BINS);
  for bin in 0..BINS {
    let mut tip = format!("≤ {}", number(found.axis.edge(bin + 1)));
    for ((group, count), path) in groups.iter().zip(&mut reached).zip(&mut paths) {
      *count += group.bins[bin];
      let at = share(*count, group);
      path.push_str(&format!("L{:.2} {:.2}", width * (bin + 1) as f64, 100.0 - 100.0 * at));
      tip.push_str(&format!("\n{}: {}", escape(&words.name(group)), percent(at)));
    }
    tips.push(tip);
  }
  let paths = paths.into_iter().zip(HUES).collect::<Vec<_>>();
  let y_ticks = [0.0, 25.0, 50.0, 75.0, 90.0, 100.0].map(|t| (t, format!("{t}%")));
  plot(label, &paths, &y_ticks, x_ticks, &tips, false)
}

/// The figure of a file with several rows per group: three views per value and split.
fn distributions(words: Words, request: &Request<'_>, splits: &[String], parts: &mut Parts) {
  for (v, value) in request.values.iter().enumerate() {
    let found = chart_stats::distribution(request.rows, v);
    let axis = &found.axis;
    let x_ticks = ticks(axis.lo, axis.hi, axis.log)
      .into_iter()
      .map(|t| (100.0 * axis.position(t), significant(t, 6)))
      .collect::<Vec<_>>();
    let x_label =
      if axis.log { format!("{}{}", value.label, words.log_axis()) } else { value.label.clone() };
    for (g, (split, groups)) in splits.iter().zip(&found.splits).enumerate() {
      let class = format!("p v{v} g{g}");
      let many = groups.len() > 1;
      parts.figures.push_str(&format!(
        "<div class=\"{class} fh\"><div class=\"yl\">{}</div>{}<div class=\"xl\">{}</div></div>\n",
        words.bin_share(many),
        histogram(words, &found, groups, &x_ticks),
        escape(&x_label)
      ));
      parts.figures.push_str(&format!(
        "<div class=\"{class} fc\"><div class=\"yl\">{}</div>{}<div class=\"xl\">{}</div></div>\n",
        words.share_at_or_below(),
        cumulative(words, split, &found, groups, &x_ticks),
        escape(&x_label)
      ));
      let mut bars = String::new();
      for (fraction, percentile) in [(0.5, "P50"), (0.9, "P90")] {
        let at = groups.iter().map(|group| quantile(&group.sorted, fraction)).collect::<Vec<_>>();
        let largest = full_width(at.iter().copied());
        let rows = groups
          .iter()
          .zip(&at)
          .zip(HUES)
          .map(|((group, &x), hue)| bar(&words.name(group), x, largest, hue))
          .collect::<String>();
        bars.push_str(&format!(
          "<div class=\"bars\"><div class=\"yl\">{percentile} · {}</div>{rows}</div>",
          escape(&value.label)
        ));
      }
      parts.figures.push_str(&format!("<div class=\"{class} fb two\">{bars}</div>\n"));

      let total = found.total.len();
      let row = |name: &str, group: &Group, hue: &str, class: &str, few: &str| {
        let cells = [
          group.mean(),
          group.quantile(0.5),
          group.quantile(0.9),
          group.quantile(0.99),
          group.quantile(1.0),
        ]
        .map(|x| format!("<td>{}</td>", number(x)))
        .concat();
        format!(
          "<tr{class}><td><s style=\"background:{hue}\"></s>{}{few}</td><td>{}</td><td>{}</td>{cells}</tr>",
          escape(name),
          grouped(group.len() as u64),
          percent(group.len() as f64 / total as f64)
        )
      };
      let split_by = g > 0;
      let mut body = String::new();
      if split_by {
        for (group, hue) in groups.iter().zip(HUES) {
          body.push_str(&row(&words.name(group), group, hue, "", words.few(group.len() as u64)));
        }
      }
      body.push_str(&if split_by {
        row(words.total(), &found.total, TOTAL_HUE, " class=\"tot\"", "")
      } else {
        let few = words.few(total as u64);
        row(words.all(), &found.total, HUES[0], " class=\"tot\"", few)
      });
      let head = [
        if split_by { split.as_str() } else { words.scope() },
        words.sample_count(),
        words.share(),
        words.mean(),
        "P50",
        "P90",
        "P99",
        words.max(),
      ]
      .map(str::to_owned);
      parts.table(&class, &head, &body);

      let sum = grouped(groups.iter().map(|group| group.len() as u64).sum());
      let text = words.rows_count(&RowsCount {
        counted: &grouped(total as u64),
        split: split_by.then_some((groups.len(), sum.as_str())),
        file: &grouped(request.rows.len as u64),
        blank: (found.blank > 0).then(|| grouped(found.blank as u64)).as_deref(),
        below: &grouped(found.total.below as u64),
        above: &grouped(found.total.above as u64),
      });
      parts.count(&class, &text);
    }
  }
}

/// One row of radio buttons; a single option needs none.
fn selector(label: &str, name: &str, options: &[(String, &str)]) -> String {
  if options.len() < 2 {
    return String::new();
  }
  let buttons = options
    .iter()
    .enumerate()
    .map(|(i, (class, text))| {
      let checked = if i == 0 { " checked" } else { "" };
      format!(
        "<label><input type=\"radio\" name=\"{name}\" class=\"{class}\"{checked}><em>{}</em></label>",
        escape(text)
      )
    })
    .collect::<String>();
  format!(
    "<div class=\"sel\" role=\"radiogroup\" aria-label=\"{}\"><span>{}</span>{buttons}</div>\n",
    escape(label),
    escape(label)
  )
}

/// The figure's id, from everything the figure is made of, so that the same input gives the same bytes.
fn figure_id(request: &Request<'_>) -> String {
  let mut hash = Sha256::new();
  let specs = request.values.iter().chain(request.groupings);
  let fields = specs
    .flat_map(|spec| spec.columns.iter().chain([&spec.label]).map(String::as_str).chain([""]))
    .chain([request.population, request.file_name, request.source]);
  for field in fields {
    hash.update((field.len() as u64).to_le_bytes());
    hash.update(field.as_bytes());
  }
  hash.update([u8::from(request.rows.counts.is_some())]);
  let hex = hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect::<String>();
  format!("{ID_PREFIX}{}", &hex[..ID_HEX])
}

/// The fragment: the style element and the figure.
pub(crate) fn fragment(request: &Request<'_>) -> String {
  let words = Words::of(request.population);
  let id = figure_id(request);
  let single = request.rows.single;
  let mut splits = request.groupings.iter().map(|spec| spec.label.clone()).collect::<Vec<_>>();
  if !single {
    splits.insert(0, words.no_split().to_owned());
  }
  let mut parts = Parts::default();
  if single {
    single_rows(words, request, &mut parts);
  } else {
    distributions(words, request, &splits, &mut parts);
  }
  let groupings =
    splits.iter().enumerate().map(|(i, l)| (format!("g{i}"), l.as_str())).collect::<Vec<_>>();
  let views = words.views();
  let views = VIEWS.iter().zip(views).map(|(v, l)| (format!("f{v}"), l)).collect::<Vec<_>>();
  let views = if single { &[][..] } else { &views[..] };
  let values = request
    .values
    .iter()
    .enumerate()
    .map(|(i, spec)| (format!("v{i}"), spec.label.as_str()))
    .collect::<Vec<_>>();
  let selectors = [
    selector(words.group_by(), &format!("{id}g"), &groupings),
    selector(words.view(), &format!("{id}f"), views),
    selector(words.value(), &format!("{id}v"), &values),
  ]
  .concat();
  let (groupings, values, views) = (splits.len(), values.len(), views.len().max(1));
  format!(
    "<style>{}</style>\n<figure class=\"{FIGURE_CLASS}\" id=\"{id}\" {SHAPE_ATTRIBUTE}=\"{groupings} {values} {views}\" \
     data-nolabel>\n{selectors}<div class=\"pop\"><strong>{}</strong>{}{}</div>\n{}{}{}<figcaption><span class=\"lb fact \
     dl-local\">{} · {}</span></figcaption>\n</figure>\n",
    style(&id, groupings, values, views),
    words.what_counts(),
    words.colon(),
    escape(request.population),
    parts.counts,
    parts.figures,
    parts.tables,
    words.fact(),
    escape(request.file_name)
  )
}

#[cfg(test)]
pub(crate) mod tests {
  use charliebot_html::dom::parse_dom;

  use super::*;

  /// The fragment of a small rows text with one value column `v` and one grouping column `g`.
  pub(crate) fn sample_fragment(text: &str, population: &str, count: Option<&str>) -> String {
    let values = [Spec::value("v")];
    let groupings = [Spec::grouping("g")];
    let rows = chart_stats::read_rows(text, &values, &groupings, count).unwrap();
    fragment(&Request {
      rows: &rows,
      values: &values,
      groupings: &groupings,
      population,
      file_name: "rows.csv",
      source: text,
    })
  }

  #[test]
  fn file_and_option_text_is_escaped() {
    let text = "v,g\n1,<script>x</script>\n2,<script>x</script>\n3,\"a\"\"'&\tb\"\n";
    let out = sample_fragment(text, "rows <b>\"here\"</b> $1", None);
    assert!(!out.contains("<script") && !out.contains("<b>\"") && !out.contains('\t'));
    let nodes = parse_dom(&out).unwrap();
    assert!(find(&nodes, 0, "script", &[]).is_empty());
    let population = find(&nodes, 0, "div", &["pop"])[0];
    assert!(element_text(&nodes, population).ends_with("rows <b>\"here\"</b> $1"));
    assert_eq!(out, sample_fragment(text, "rows <b>\"here\"</b> $1", None));
  }

  #[test]
  fn one_row_per_group_draws_one_bar_per_row_without_a_view_selector() {
    let out = sample_fragment("v,g,n\n1,a,40\n2,b,50\n,c,60\n", "rows", Some("n"));
    let nodes = parse_dom(&out).unwrap();
    assert!(find(&nodes, 0, "input", &[]).is_empty());
    assert!(find(&nodes, 0, "svg", &[]).is_empty());
    assert_eq!(find(&nodes, 0, "div", &["br"]).len(), 2);
    let total = find(&nodes, 0, "tr", &["tot"])[0];
    assert!(element_text(&nodes, total).contains("90"));
  }
}
