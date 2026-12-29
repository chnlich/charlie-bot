//! The HTML fragment of `charliebot artifact chart`: one style element and one figure whose radio buttons and CSS
//! alone select what shows. `style` also gives `artifact check` the exact bytes it accepts for a figure's style.

use std::fmt::Display;

use charliebot_core::str_methods::group_thousands;
use charliebot_core::text_repr::sha256_bytes_hex;
use charliebot_html::EscapeContext;
use charliebot_html::dom::{Element, element_text, find, has_ancestor};

use crate::chart_stats::{self, Axis, BINS, Distribution, Group, MAX_GROUPS, Rows, Spec};
use crate::chart_words::{self, Words};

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
/// The width of one bin in a plot 100 wide.
const BIN_WIDTH: f64 = 100.0 / BINS as f64;
/// The views: the letter of each one's class and its button.
const VIEWS: [(&str, chart_words::Text); 3] = [
  ("h", chart_words::HISTOGRAM),
  ("c", chart_words::CUMULATIVE),
  ("b", chart_words::COMPARE_GROUPS),
];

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
      VIEWS
        .iter()
        .map(|(v, _)| format!("#U:has(input.f{v}:checked) .p:is(.fh,.fc,.fb):not(.f{v})")),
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
    .map(|number| number.parse().ok())
    .collect::<Option<Vec<usize>>>()?;
  let [groupings, values, views @ (1 | 3)] = shape[..] else { return None };
  (groupings <= MAX_OPTIONS && values <= MAX_OPTIONS).then(|| style(id, groupings, values, views))
}

/// Whether the element sits in a figure that the command wrote.
pub(crate) fn in_figure(nodes: &[Element], index: usize) -> bool {
  has_ancestor(nodes, index, None, |node| {
    node.classes.contains(FIGURE_CLASS) && expected_style(node).is_some()
  })
}

/// The page's style blocks without the unchanged style of each chart figure.
pub(crate) fn other_styles(nodes: &[Element]) -> Vec<String> {
  let mut styles = find(nodes, 0, "style", &[])
    .into_iter()
    .map(|style| element_text(nodes, style))
    .collect::<Vec<_>>();
  for figure in find(nodes, 0, "figure", &[FIGURE_CLASS]) {
    let expected = expected_style(&nodes[figure]);
    if let Some(found) = styles.iter().position(|text| Some(text) == expected.as_ref()) {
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
  let text = text.replace(char::is_control, " ");
  charliebot_html::escape(&text, EscapeContext::QuotedAttribute).replace('$', "&#36;")
}

/// `value` rounded to `digits` significant digits, in its shortest decimal form.
fn significant(value: f64, digits: usize) -> String {
  let rounded = format!("{value:.*e}", digits - 1).parse::<f64>();
  rounded.expect("a formatted float parses back").to_string()
}

fn number(value: f64) -> String {
  let size = value.abs();
  if size >= 1000.0 {
    let sign = if value < 0.0 { "-" } else { "" };
    format!("{sign}{}", group_thousands(size.round() as u64))
  } else if size >= 1.0 {
    format!("{value:.1}")
  } else if value == 0.0 {
    "0".to_owned()
  } else {
    significant(value, 3)
  }
}

fn percent(share: f64) -> String {
  let digits = if share >= 0.001 || share == 0.0 { 1 } else { 2 };
  format!("{:.digits$}%", 100.0 * share)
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
  let step = [base, base * 2.0, base * 5.0]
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
  let marks = |ticks: &[(f64, String)], axis: char, side: &str| {
    ticks
      .iter()
      .map(|(at, text)| {
        format!(
          "<i class=\"g{axis}\" style=\"{side}:{at:.2}%\"></i><b class=\"t{axis}\" style=\"{side}:{at:.2}%\">{}</b>",
          escape(text)
        )
      })
      .collect::<String>()
  };
  let grid = marks(x_ticks, 'x', "left") + &marks(y_ticks, 'y', "bottom");
  let series = paths
    .iter()
    .map(|(d, hue)| {
      let filled = if fill { format!("{hue}33") } else { "none".to_owned() };
      format!("<path d=\"{d}\" fill=\"{filled}\" stroke=\"{hue}\"/>")
    })
    .collect::<String>();
  // Each tip arrives escaped; its line breaks stay, and the tooltip shows them.
  let hits = tips
    .iter()
    .enumerate()
    .map(|(bin, tip)| {
      format!(
        "<rect x=\"{:.2}\" y=\"0\" width=\"{BIN_WIDTH:.2}\" height=\"100\"><title>{tip}</title></rect>",
        bin as f64 * BIN_WIDTH
      )
    })
    .collect::<String>();
  format!(
    "<div class=\"plot\">{grid}<svg viewBox=\"0 0 100 100\" preserveAspectRatio=\"none\" role=\"img\" \
     aria-label=\"{}\">{series}<g class=\"hit\">{hits}</g></svg></div>",
    escape(label)
  )
}

/// The largest of the values that are shares of one full length, or 1 when none is positive.
fn full_length(values: impl Iterator<Item = f64>) -> f64 {
  let largest = values.fold(0.0, f64::max);
  if largest > 0.0 { largest } else { 1.0 }
}

/// A heading over one bar for each name, value and hue.
fn bars<'a>(heading: &str, bars: impl Iterator<Item = (&'a str, f64, &'a str)> + Clone) -> String {
  let largest = full_length(bars.clone().map(|(_, value, _)| value));
  let bars = bars
    .map(|(name, value, hue)| {
      format!(
        "<div class=\"br\"><span>{}</span><i><u style=\"width:{:.1}%;background:{hue}\"></u></i><b>{}</b></div>",
        escape(name),
        (100.0 * value / largest).max(0.0),
        number(value)
      )
    })
    .collect::<String>();
  format!("<div class=\"yl\">{}</div>{bars}", escape(heading))
}

/// What the figure shows for one value under one split.
struct Panel<'a> {
  count: String,
  /// Each view's class and drawing.
  views: Vec<(&'static str, String)>,
  table_head: Vec<&'a str>,
  table_rows: String,
}

/// The panels of value `v` in a file with one row per group: one bar per row.
fn single_panels<'a>(
  words: Words,
  request: &'a Request<'_>,
  splits: &[&'a str],
  v: usize,
) -> Vec<Panel<'a>> {
  let Rows { values, keys, counts, len, .. } = request.rows;
  let label = request.values[v].label.as_str();
  let panel = |(split, keys): (&&'a str, &Vec<Vec<String>>)| {
    let drawn = (0..*len)
      .filter_map(|row| {
        Some((words.key(&keys[row]), values[v][row]?, counts.as_ref().map(|n| n[row])))
      })
      .collect::<Vec<_>>();
    let mut table_rows = String::new();
    for (name, x, n) in &drawn {
      let few = n.map_or("", |n| words.few(n));
      let n = n.map_or(String::new(), |n| format!("<td>{}</td>", group_thousands(n)));
      table_rows += &format!("<tr><td>{}{few}</td>{n}<td>{}</td></tr>", escape(name), number(*x));
    }
    let mut table_head = vec![*split, label];
    let samples = counts.as_ref().map(|_| drawn.iter().filter_map(|&(_, _, n)| n).sum::<u64>());
    if let Some(samples) = samples {
      table_head.insert(1, words.pick(chart_words::SAMPLE_COUNT));
      table_rows += &format!(
        "<tr class=\"tot\"><td>{}</td><td>{}</td><td></td></tr>",
        words.pick(chart_words::TOTAL),
        group_thousands(samples)
      );
    }
    let bars = bars(label, drawn.iter().map(|(name, x, _)| (name.as_str(), *x, HUES[0])));
    let count = words.single_count(drawn.len(), samples, *len);
    Panel { count, views: vec![("fb", bars)], table_head, table_rows }
  };
  splits.iter().zip(keys).map(panel).collect()
}

/// The histogram view: one plot, or one small plot per group on the same vertical scale.
fn histogram(words: Words, axis: &Axis, groups: &[Group], x_ticks: &[(f64, String)]) -> String {
  let height =
    1.08 * full_length(groups.iter().flat_map(|group| group.bins.map(|n| group.share(n))));
  let many = groups.len() > 1;
  let mut y_values = ticks(0.0, height, false);
  if many {
    // A small plot has room for its lowest and highest tick.
    y_values = y_values.iter().copied().step_by((y_values.len() - 1).max(1)).collect();
  }
  let y_ticks = y_values.iter().map(|&t| (100.0 * t / height, percent(t))).collect::<Vec<_>>();
  let mut out = String::new();
  for (j, (group, hue)) in groups.iter().zip(HUES).enumerate() {
    let name = escape(&group.name);
    let mut d = "M0 100".to_owned();
    let mut tips = Vec::with_capacity(BINS);
    for (bin, &count) in group.bins.iter().enumerate() {
      let y = 100.0 - 100.0 * count as f64 / group.len() as f64 / height;
      d += &format!("V{y:.2}H{:.2}", BIN_WIDTH * (bin + 1) as f64);
      tips.push(format!(
        "{}–{}\n{name}: {} (n={})",
        number(axis.edge(bin)),
        number(axis.edge(bin + 1)),
        percent(group.share(count)),
        group_thousands(count)
      ));
    }
    d += "V100";
    let few = words.few(group.len() as u64);
    if many || !few.is_empty() {
      out += &format!(
        "<div class=\"gl\"><s style=\"background:{hue}\"></s>{name} · n={}{few}</div>",
        group_thousands(group.len())
      );
    }
    let size = if many { "sm" } else { "lg" };
    let last = if j == groups.len() - 1 { " last" } else { "" };
    let label = format!("{}: {}", group.name, words.pick(chart_words::HISTOGRAM));
    let plot = plot(&label, &[(d, hue)], &y_ticks, x_ticks, &tips, true);
    out += &format!("<div class=\"{size}{last}\">{plot}</div>");
  }
  out
}

/// The cumulative view: one line per group on one plot.
fn cumulative(label: &str, axis: &Axis, groups: &[Group], x_ticks: &[(f64, String)]) -> String {
  let mut tips =
    (1..=BINS).map(|edge| format!("≤ {}", number(axis.edge(edge)))).collect::<Vec<_>>();
  let mut paths = Vec::new();
  for (group, hue) in groups.iter().zip(HUES) {
    let mut reached = group.below;
    let mut path = format!("M0 {:.2}", 100.0 - 100.0 * group.share(reached));
    for (bin, count) in group.bins.iter().enumerate() {
      reached += count;
      let at = group.share(reached);
      path += &format!("L{:.2} {:.2}", BIN_WIDTH * (bin + 1) as f64, 100.0 - 100.0 * at);
      tips[bin] += &format!("\n{}: {}", escape(&group.name), percent(at));
    }
    paths.push((path, hue));
  }
  let y_ticks = [0.0, 25.0, 50.0, 75.0, 90.0, 100.0].map(|t| (t, format!("{t}%")));
  plot(label, &paths, &y_ticks, x_ticks, &tips, false)
}

/// The panels of value `v` in a file with several rows per group: three views per split.
fn distribution_panels<'a>(
  words: Words,
  request: &'a Request<'_>,
  splits: &[&'a str],
  v: usize,
) -> Vec<Panel<'a>> {
  let label = &request.values[v].label;
  let found = chart_stats::distribution(request.rows, v, words);
  let Distribution { axis, total, blank, splits: split_groups } = &found;
  let x_ticks = ticks(axis.lo, axis.hi, axis.log)
    .into_iter()
    .map(|t| (100.0 * axis.position(t), significant(t, 6)))
    .collect::<Vec<_>>();
  let log = if axis.log { words.pick(chart_words::LOG_AXIS) } else { "" };
  let plotted = |heading: chart_words::Text, plot: String| {
    format!(
      "<div class=\"yl\">{}</div>{plot}<div class=\"xl\">{}{log}</div>",
      words.pick(heading),
      escape(label)
    )
  };
  let row = |name: &str, group: &Group, hue: &str, class: &str, few: &str| {
    let cell = |x: f64| format!("<td>{}</td>", number(x));
    let quantiles = [0.5, 0.9, 0.99, 1.0].map(|fraction| cell(group.quantile(fraction))).concat();
    format!(
      "<tr{class}><td><s style=\"background:{hue}\"></s>{}{few}</td><td>{}</td><td>{}</td>{}{quantiles}</tr>",
      escape(name),
      group_thousands(group.len()),
      percent(total.share(group.len())),
      cell(group.mean())
    )
  };
  let total_class = " class=\"tot\"";
  let panel = |(g, (split, groups)): (usize, (&&'a str, &Vec<Group>))| {
    let split_by = g > 0;
    let bin_share =
      if groups.len() > 1 { chart_words::BIN_SHARE_PER_GROUP } else { chart_words::BIN_SHARE };
    let compared = [(0.5, "P50"), (0.9, "P90")].map(|(fraction, percentile)| {
      let values = groups
        .iter()
        .zip(HUES)
        .map(|(group, hue)| (group.name.as_str(), group.quantile(fraction), hue));
      format!("<div class=\"bars\">{}</div>", bars(&format!("{percentile} · {label}"), values))
    });
    let class = if split_by { "" } else { total_class };
    let mut table_rows = groups
      .iter()
      .zip(HUES)
      .map(|(group, hue)| row(&group.name, group, hue, class, words.few(group.len() as u64)))
      .collect::<String>();
    if split_by {
      let name = words.pick(chart_words::TOTAL);
      table_rows += &row(name, total, "transparent", total_class, "");
    }
    let sum = groups.iter().map(Group::len).sum();
    let split_sum = split_by.then_some((groups.len(), sum));
    Panel {
      count: words.rows_count(total.len(), *blank, total.below, total.above, split_sum),
      views: vec![
        ("fh", plotted(bin_share, histogram(words, axis, groups, &x_ticks))),
        ("fc", plotted(chart_words::SHARE_AT_OR_BELOW, cumulative(split, axis, groups, &x_ticks))),
        ("fb two", compared.concat()),
      ],
      table_head: vec![
        if split_by { split } else { words.pick(chart_words::SCOPE) },
        words.pick(chart_words::SAMPLE_COUNT),
        words.pick(chart_words::SHARE),
        words.pick(chart_words::MEAN),
        "P50",
        "P90",
        "P99",
        words.pick(chart_words::MAX),
      ],
      table_rows,
    }
  };
  splits.iter().zip(split_groups).enumerate().map(panel).collect()
}

/// One row of radio buttons, each with the class `<kind><option>`; a single option needs none.
fn selector<'a, T: Display>(
  label: &str,
  id: &str,
  kind: char,
  options: impl IntoIterator<Item = (T, &'a str)>,
) -> String {
  let buttons = options
    .into_iter()
    .enumerate()
    .map(|(i, (option, text))| {
      let checked = if i == 0 { " checked" } else { "" };
      format!(
        "<label><input type=\"radio\" name=\"{id}{kind}\" class=\"{kind}{option}\"{checked}><em>{}</em></label>",
        escape(text)
      )
    })
    .collect::<Vec<_>>();
  if buttons.len() < 2 {
    return String::new();
  }
  format!(
    "<div class=\"sel\" role=\"radiogroup\" aria-label=\"{label}\"><span>{label}</span>{}</div>\n",
    buttons.concat()
  )
}

/// The figure's id, from everything the figure is made of, so that the same input gives the same bytes.
fn figure_id(request: &Request<'_>) -> String {
  let mut input = Vec::new();
  let specs = request.values.iter().chain(request.groupings);
  let fields = specs
    .flat_map(|spec| spec.columns.iter().chain([&spec.label]).map(String::as_str).chain([""]))
    .chain([request.population, request.file_name, request.source]);
  for field in fields {
    input.extend_from_slice(&(field.len() as u64).to_le_bytes());
    input.extend_from_slice(field.as_bytes());
  }
  input.push(u8::from(request.rows.counts.is_some()));
  let hex = sha256_bytes_hex(&input);
  format!("{ID_PREFIX}{}", &hex[..ID_HEX])
}

/// The fragment: the style element and the figure.
pub(crate) fn fragment(request: &Request<'_>) -> String {
  let words = Words::of(request.population);
  let id = figure_id(request);
  let [values, mut splits] = [request.values, request.groupings]
    .map(|specs| specs.iter().map(|spec| spec.label.as_str()).collect::<Vec<_>>());
  let views = if request.rows.single { &VIEWS[2..] } else { &VIEWS };
  if !request.rows.single {
    splits.insert(0, words.pick(chart_words::NO_SPLIT));
  }
  let [mut counts, mut figures, mut tables] = [const { String::new() }; 3];
  for v in 0..values.len() {
    let panels = if request.rows.single { single_panels } else { distribution_panels };
    for (g, panel) in panels(words, request, &splits, v).iter().enumerate() {
      let class = format!("p v{v} g{g}");
      counts += &format!("<div class=\"{class} cnt\">{}</div>\n", escape(&panel.count));
      for (view, drawing) in &panel.views {
        figures += &format!("<div class=\"{class} {view}\">{drawing}</div>\n");
      }
      let head = panel
        .table_head
        .iter()
        .map(|cell| format!("<th>{}</th>", escape(cell)))
        .collect::<String>();
      let rows = &panel.table_rows;
      tables += &format!("<div class=\"{class} t\"><table><tr>{head}</tr>{rows}</table></div>\n");
    }
  }
  let view_buttons = views.iter().map(|&(view, label)| (view, words.pick(label)));
  let selectors = [
    selector(words.pick(chart_words::GROUP_BY), &id, 'g', splits.iter().copied().enumerate()),
    selector(words.pick(chart_words::VIEW), &id, 'f', view_buttons),
    selector(words.pick(chart_words::VALUE), &id, 'v', values.iter().copied().enumerate()),
  ]
  .concat();
  let (groupings, values, views) = (splits.len(), values.len(), views.len());
  format!(
    "<style>{}</style>\n<figure class=\"{FIGURE_CLASS}\" id=\"{id}\" {SHAPE_ATTRIBUTE}=\"{groupings} {values} {views}\" \
     data-nolabel>\n{selectors}<div class=\"pop\"><strong>{}</strong>{}{}</div>\n{counts}{figures}{tables}<figcaption>\
     <span class=\"lb fact dl-local\">{} · {}</span></figcaption>\n</figure>\n",
    style(&id, groupings, values, views),
    words.pick(chart_words::WHAT_COUNTS),
    words.pick(chart_words::COLON),
    escape(request.population),
    words.pick(chart_words::FACT),
    escape(request.file_name)
  )
}

#[cfg(test)]
pub(crate) mod tests {
  use charliebot_html::dom::parse_dom;

  use super::*;

  /// The fragment of a small rows text: each `v` column is a value, `g` the grouping, and `n` the sample count.
  pub(crate) fn sample_fragment(text: &str, population: &str) -> String {
    let header = text.lines().next().unwrap().split(',').collect::<Vec<_>>();
    let values = header.iter().filter(|name| name.starts_with('v')).map(|name| Spec::value(name));
    let values = values.collect::<Vec<_>>();
    let groupings = [Spec::grouping("g")];
    let count = header.contains(&"n").then_some("n");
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
  fn large_whole_values_keep_the_integer_digits() {
    assert_eq!(number(1_000_000_000_000_000_128.0), "1,000,000,000,000,000,128");
  }

  #[test]
  fn file_and_option_text_is_escaped() {
    let text = "v,g\n1,<script>x</script>\n2,<script>x</script>\n3,\"a\"\"'&\tb\"\n";
    let out = sample_fragment(text, "rows <b>\"here\"</b> $1");
    assert!(!out.contains("<script") && !out.contains("<b>\"") && !out.contains(['\t', '$']));
    let nodes = parse_dom(&out).unwrap();
    let population = find(&nodes, 0, "div", &["pop"])[0];
    assert!(element_text(&nodes, population).ends_with("rows <b>\"here\"</b> $1"));
    assert_eq!(out, sample_fragment(text, "rows <b>\"here\"</b> $1"));
  }

  #[test]
  fn each_choice_of_buttons_shows_the_count_drawing_and_table_of_one_grouping_and_value() {
    let nodes = parse_dom(&sample_fragment("v,v2,g\n1,4,a\n2,5,a\n3,6,b\n", "rows")).unwrap();
    let style = element_text(&nodes, find(&nodes, 0, "style", &[])[0]);
    let buttons = find(&nodes, 0, "input", &[]);
    let class = |&button: &usize| nodes[button].attrs["class"].clone().unwrap();
    assert_eq!(buttons.iter().map(class).collect::<String>(), "g0g1fhfcfbv0v1");
    for button in buttons.iter().map(class) {
      assert!(style.contains(&format!(":has(input.{button}:checked) .p:")), "{button}");
    }
    for choice in ["v0 g0", "v0 g1", "v1 g0", "v1 g1"] {
      let classes = ["p"].into_iter().chain(choice.split(' ')).collect::<Vec<_>>();
      let shown = find(&nodes, 0, "div", &classes);
      for part in ["cnt", "fh", "fc", "fb", "t"] {
        let parts = shown.iter().filter(|&&node| nodes[node].classes.contains(part));
        assert_eq!(parts.count(), 1, "{choice} {part}");
      }
    }
  }

  #[test]
  fn one_row_per_group_draws_one_bar_per_row_without_a_view_selector() {
    let nodes = parse_dom(&sample_fragment("v,g,n\n1,a,40\n2,b,50\n,c,60\n", "rows")).unwrap();
    let count = |tag: &str, classes: &[&str]| find(&nodes, 0, tag, classes).len();
    assert_eq!((count("input", &[]), count("svg", &[]), count("div", &["br"])), (0, 0, 2));
    assert!(element_text(&nodes, find(&nodes, 0, "tr", &["tot"])[0]).contains("90"));
  }
}
