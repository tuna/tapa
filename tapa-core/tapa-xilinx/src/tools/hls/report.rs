//! HLS report parsers: `csynth.xml` and utilization `.rpt`.
//!
//! `parse_csynth_xml` pulls the well-known top-level scalars that TAPA
//! consumes (top module name, target part, target and estimated clock
//! periods) out of the HLS report XML. `parse_utilization_rpt` walks
//! Vivado's hierarchical ASCII table.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;

use camino::{Utf8Path, Utf8PathBuf};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tapa_ir::{Area, Resource};

use crate::error::{Result, XilinxError};

fn argument_ports(bytes: &[u8], name: &str) -> Result<HashMap<String, Vec<Interface>>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Report {
        user_assignments: UserAssignments,
        args: Option<Arguments>,
    }
    #[derive(Deserialize)]
    struct Arguments {
        #[serde(default, rename = "Arg")]
        list: Vec<Argument>,
    }
    #[derive(Deserialize)]
    struct Argument {
        #[serde(rename = "@ArgName")]
        name: String,
        #[serde(rename = "hwRefs")]
        ports: Option<Ports>,
    }
    #[derive(Deserialize)]
    struct Ports {
        #[serde(rename = "hwRef", default)]
        list: Vec<Interface>,
    }
    let report: Report = quick_xml::de::from_reader(bytes)
        .map_err(|error| XilinxError::HlsReportParse(format!("invalid csynth.xml: {error}")))?;
    let user = report.user_assignments;
    // Keep literal names accepted by direct callers of this reader.
    let matches = user.top() == Some(name)
        || user.top_model_name.or(user.top_module_name).as_deref() == Some(name);
    if !matches {
        return Ok(HashMap::new());
    }
    let mut args = HashMap::new();
    for arg in report.args.into_iter().flat_map(|a| a.list) {
        let Some(ports) = arg.ports else { continue };
        if args
            .get(&arg.name)
            .is_some_and(|previous| previous != &ports.list)
        {
            return Err(XilinxError::HlsPortConflict(format!(
                "module `{name}` lists different interfaces for `{}`",
                arg.name
            )));
        }
        args.insert(arg.name, ports.list);
    }
    Ok(args)
}

/// Restore kernel argument names in the AXIS shell, before replacing its
/// dummy body. HLS can use another argument's source name as an alias.
pub fn axis_renames(
    bytes: &[u8],
    name: &str,
    task: &tapa_ir::Task,
    target: tapa_ir::Target,
    has_pin: impl Fn(&str, tapa_protocol::PortDir) -> bool,
) -> Result<BTreeMap<String, String>> {
    use tapa_protocol::{axis_ports, hls_input_matches, stream_signals};
    let args = argument_ports(bytes, name)?;
    let controls = task.control_names(target);
    let mut renames = BTreeMap::new();
    for port in &task.ports {
        if !port.cat.is_stream() || port.ring.is_some() || port.aie_plio.is_some() {
            continue;
        }
        let pins = axis_ports(port.cat.is_output_stream());
        for lane in controls.kernel_arg_names(port, target) {
            let Some([interface]) = args.get(&lane).map(Vec::as_slice) else {
                continue;
            };
            let base = &interface.name;
            if interface.kind != "interface"
                || interface.usage != "data"
                || !hls_input_matches(&lane, base)
                || !stream_signals(base, &pins).all(|(n, p)| has_pin(&n, p.direction))
            {
                continue;
            }
            for suffix in pins.iter().map(|p| p.suffix).chain(["_TKEEP"]) {
                let pin = format!("{base}{suffix}");
                if renames.insert(pin, format!("{lane}{suffix}")).is_some() {
                    return Err(XilinxError::HlsPortConflict(format!(
                        "module `{name}` has a shared AXIS interface `{base}`"
                    )));
                }
            }
        }
    }
    renames.retain(|from, to| from != to);
    Ok(renames)
}

/// Vitis names the data and peek groups independently. The aggregate
/// report lists all data lanes followed by all peek lanes for each FIFO.
///
/// Resolve logical arguments using the hardware references of the matching
/// module. Ignore incomplete interfaces so old reports can use declarations.
pub fn port_bindings(
    bytes: &[u8],
    name: &str,
    task: &tapa_ir::Task,
    has_pin: impl Fn(&str, tapa_protocol::PortDir) -> bool,
) -> Result<(tapa_ir::port::HlsFifos, Option<tapa_ir::port::HlsLeafPorts>)> {
    use tapa_ir::port::{HlsFifo, HlsFifos};

    let mut args = argument_ports(bytes, name)?;
    let mut fifos = HlsFifos::new();
    let mut claimed = HashSet::new();
    for port in &task.ports {
        if !port.cat.is_stream() || port.cat.is_frames() {
            continue;
        }
        let Some(mut refs) = args.remove(&port.name) else {
            continue;
        };
        let count = port.kernel_arg_count() as usize;
        if refs.len() != 2 * count {
            continue;
        }
        let peeks = refs.split_off(count);
        for ((lane, primary), peek) in port.stream_names().zip(refs).zip(peeks) {
            let group = HlsFifo {
                primary: primary.name,
                peek: peek.name,
                writes: port.cat.is_output_stream(),
            };
            let pins = tapa_protocol::fifo_signals(&group.primary, &group.peek, group.writes)
                .filter(|(_, _, peek)| group.pin_group(*peek).is_some())
                .map(|(pin, kind, _)| has_pin(&pin, kind.direction).then_some(pin))
                .collect::<Option<Vec<_>>>();
            let Some(pins) = pins else { continue };
            for pin in pins {
                if let Some(pin) = claimed.replace(pin) {
                    return Err(XilinxError::HlsPortConflict(format!(
                        "module `{name}` has a shared FIFO pin `{pin}`"
                    )));
                }
            }
            fifos.insert(lane.into_owned(), group);
        }
    }
    Ok((fifos, leaf_inputs(task, &args, has_pin)))
}

#[derive(Deserialize, PartialEq, Eq)]
struct Interface {
    #[serde(rename = "@interface", default)]
    name: String,
    #[serde(rename = "@type", default)]
    kind: String,
    #[serde(rename = "@usage", default)]
    usage: String,
}

// Bind the whole leaf signature together. Vitis can exchange the natural
// and numbered spelling of an async input and a scalar or direct address.
fn leaf_inputs(
    task: &tapa_ir::Task,
    args: &HashMap<String, Vec<Interface>>,
    has_pin: impl Fn(&str, tapa_protocol::PortDir) -> bool,
) -> Option<tapa_ir::port::HlsLeafPorts> {
    use tapa_ir::ArgCategory::{AsyncMmap, Mmap, Scalar};
    use tapa_protocol::PortDir::{Input, Output};
    if task.level != tapa_ir::TaskLevel::Lower || !task.ports.iter().any(|p| p.cat == AsyncMmap) {
        return None;
    }
    let mut leaf = tapa_ir::port::HlsLeafPorts::default();
    let mut used = HashSet::new();
    for port in &task.ports {
        let name = &port.name;
        let refs = args.get(name).map(Vec::as_slice).unwrap_or_default();
        let mut input = |base: &str, usage: &str| {
            let mut pins = refs
                .iter()
                .filter(|p| tapa_protocol::hls_input_matches(base, &p.name));
            let pin = pins.next()?;
            (pins.next().is_none()
                && pin.kind == "port"
                && pin.usage == usage
                && has_pin(&pin.name, Input)
                && used.insert(pin.name.as_str()))
            .then(|| pin.name.clone())
        };
        match port.cat {
            Scalar => {
                leaf.scalars.insert(name.clone(), input(name, "data")?);
            }
            Mmap => {
                let [bus, _] = refs else { return None };
                let master = bus.name.strip_prefix(tapa_protocol::M_AXI_PREFIX)?;
                if !tapa_protocol::hls_input_matches(name, master)
                    || !has_pin(&format!("{}_ARADDR", bus.name), Output)
                {
                    return None;
                }
                leaf.memories
                    .insert(name.clone(), (master.into(), input(name, "address")?));
            }
            AsyncMmap => {
                // Both addresses and the unused write peek are single input pins.
                use tapa_protocol::{AXI_AR, AXI_AW, AXI_W};
                for suffix in [AXI_AR.fifo_extra, AXI_AW.fifo_extra, AXI_W.fifo_extra] {
                    let logical = format!("{name}_{suffix}");
                    leaf.async_inputs.insert(input(&logical, "data")?, logical);
                }
            }
            _ => {}
        }
    }
    Some(leaf)
}

/// Path of a task's top-level csynth report under `reports_dir`:
/// `<task>_csynth.xml`, falling back to `<task>.csynth.xml`.
///
/// The exact name matters: the directory also holds sub-module reports
/// such as `<task>_Pipeline_VITIS_LOOP_*_csynth.xml`, which share the
/// `_csynth.xml` suffix but carry only the sub-loop's (smaller) area, so
/// a directory scan for the suffix could pick the wrong report.
pub fn csynth_report_path(reports_dir: &Utf8Path, task_name: &str) -> Utf8PathBuf {
    let primary = reports_dir.join(format!("{task_name}_csynth.xml"));
    if primary.is_file() {
        primary
    } else {
        reports_dir.join(format!("{task_name}.csynth.xml"))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CsynthReport {
    pub top: String,
    pub part: String,
    pub target_clock_period_ns: String,
    pub estimated_clock_period_ns: String,
    /// Present when HLS reports at least one resource count, even zero.
    pub area: Option<Area>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct CsynthXml {
    user_assignments: UserAssignments,
    performance_estimates: PerformanceEstimates,
    #[serde(default)]
    area_estimates: AreaEstimates,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct UserAssignments {
    top_model_name: Option<String>,
    top_module_name: Option<String>,
    part: String,
    target_clock_period: Option<String>,
    c_target_clock_period: Option<String>,
}

impl UserAssignments {
    fn top(&self) -> Option<&str> {
        preferred([&self.top_model_name, &self.top_module_name])
    }
}

fn preferred(fields: [&Option<String>; 2]) -> Option<&str> {
    fields
        .into_iter()
        .flatten()
        .map(|text| text.trim())
        .find(|text| !text.is_empty())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct PerformanceEstimates {
    summary_of_timing_analysis: SummaryOfTimingAnalysis,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SummaryOfTimingAnalysis {
    estimated_clock_period: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct AreaEstimates {
    resources: Resources,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
struct Resources {
    bram_18k: Option<String>,
    dsp: Option<String>,
    ff: Option<String>,
    lut: Option<String>,
    uram: Option<String>,
}

impl Resources {
    fn area(&self) -> Result<Option<Area>> {
        let mut present = false;
        let area = Area::try_from_amounts(|resource| {
            let raw = match resource {
                Resource::Bram18k => &self.bram_18k,
                Resource::Dsp => &self.dsp,
                Resource::Ff => &self.ff,
                Resource::Lut => &self.lut,
                Resource::Uram => &self.uram,
            };
            let Some(raw) = raw else { return Ok(0) };
            present = true;
            area_count("csynth.xml", resource.name(), raw.trim())
        })?;
        Ok(present.then_some(area))
    }
}

/// Reports can omit resource classes. A present cell must be an integer.
fn area_count<T: std::str::FromStr<Err = std::num::ParseIntError>>(
    report: &str,
    key: &str,
    raw: &str,
) -> Result<T> {
    raw.parse().map_err(|error| {
        XilinxError::HlsReportParse(format!(
            "{report}: `{key}` area `{raw}` is not a resource count: {error}"
        ))
    })
}

/// Normalize metadata that changes between otherwise identical HLS runs.
///
/// Report dates and XML row IDs do not affect timing, area, source locations,
/// or RTL. Normalizing them at the harvest boundary keeps downstream artifacts
/// and content-addressed build caches stable.
#[must_use]
pub fn normalize_hls_report_text(text: &str) -> String {
    normalized_report(text).into_owned()
}

// Each rule sees the preceding edits, keeping the last changed buffer.
pub(in crate::tools) fn normalized_report(text: &str) -> Cow<'_, str> {
    static RULES: LazyLock<[(Regex, &str); 3]> = LazyLock::new(|| {
        let regex = |pattern| Regex::new(pattern).expect("static report regex must compile");
        let date = regex("Date:           ... ... .. ..:..:.. ....");
        let runfiles = regex(r#"(?:(?:\.\./)*/?)[^\s"<>\|,]*tapa\.runfiles/_main/tapa-lib/"#);
        [
            (date, "Date:           Tue Jan 01 00:00:00 1980"),
            (regex(r#"<row id="\d+""#), r#"<row id="0""#),
            (runfiles, "tapa-lib/"),
        ]
    });
    let mut report = Cow::Borrowed(text);
    for (pattern, value) in &*RULES {
        if let Cow::Owned(changed) = pattern.replace_all(&report, *value) {
            report = Cow::Owned(changed);
        }
    }
    report
}

pub fn parse_csynth_xml(bytes: &[u8]) -> Result<CsynthReport> {
    let parsed: CsynthXml = quick_xml::de::from_reader(bytes)
        .map_err(|e| XilinxError::HlsReportParse(format!("invalid csynth.xml: {e}")))?;

    let user = parsed.user_assignments;
    let top = user.top().ok_or_else(|| {
        XilinxError::HlsReportParse("csynth.xml does not declare a top module name".into())
    })?;
    let target =
        preferred([&user.target_clock_period, &user.c_target_clock_period]).ok_or_else(|| {
            XilinxError::HlsReportParse("csynth.xml: TargetClockPeriod not found".into())
        })?;
    let timing = parsed.performance_estimates.summary_of_timing_analysis;

    Ok(CsynthReport {
        top: top.to_owned(),
        part: user.part.trim().to_owned(),
        target_clock_period_ns: target.to_owned(),
        estimated_clock_period_ns: timing.estimated_clock_period.trim().to_owned(),
        area: parsed.area_estimates.resources.area()?,
    })
}

/// One instance in Vivado's hierarchy. Its parent is the nearest preceding
/// instance with a smaller indentation depth.
#[derive(Clone, Copy, Debug)]
pub struct UtilizationRow<'a> {
    pub device: &'a str,
    pub depth: usize,
    header: &'a str,
    cells: &'a str,
}

impl<'a> UtilizationRow<'a> {
    pub fn instance(&self) -> &'a str {
        self.cells.split('|').next().unwrap_or_default().trim()
    }

    fn columns(&self) -> impl Iterator<Item = (&'a str, &'a str)> {
        self.header
            .split('|')
            .zip(self.cells.split('|'))
            .skip(1)
            .map(|(key, value)| (key.trim(), value.trim()))
    }

    /// Repeated metrics use the last cell.
    pub fn metrics(&self) -> HashMap<&'a str, &'a str> {
        self.columns().collect()
    }

    /// Vivado reports BRAM in two sizes. Sum signed counts in 18K units
    /// before taking the magnitude. An omitted resource column contributes zero.
    pub fn area(&self) -> Result<Area> {
        let mut area = Area::default();
        let mut bram = 0_i128;
        let mut seen = HashSet::new();
        for (key, raw) in self.columns() {
            let count = || area_count::<i64>("utilization.rpt", key, raw);
            match key {
                "Total LUTs" => area.lut = count()?.unsigned_abs(),
                "FFs" => area.ff = count()?.unsigned_abs(),
                "RAMB36" => bram += i128::from(count()?) * 2,
                "RAMB18" => bram += i128::from(count()?),
                "DSP Blocks" => area.dsp = count()?.unsigned_abs(),
                "URAM" => area.uram = count()?.unsigned_abs(),
                _ => continue,
            }
            if !seen.insert(key) {
                return Err(XilinxError::HlsReportParse(format!(
                    "utilization.rpt: duplicate `{key}` column"
                )));
            }
        }
        if seen.is_empty() {
            return Err(XilinxError::HlsReportParse(
                "utilization.rpt: no recognized resource columns".into(),
            ));
        }
        area.bram_18k = bram.unsigned_abs().try_into().map_err(|_| {
            XilinxError::HlsReportParse("utilization.rpt: BRAM_18K area overflow".into())
        })?;
        Ok(area)
    }
}

/// Validate the full Vivado utilization table. Return the final top instance
/// and its descendants in source order, without building a recursive tree.
pub fn parse_utilization_rpt(
    text: &str,
) -> Result<(UtilizationRow<'_>, impl Iterator<Item = UtilizationRow<'_>>)> {
    let mut device = "";
    let mut lines = text.lines().map(str::trim).filter_map(move |line| {
        let mut words = line.split_whitespace();
        if words.by_ref().take(3).eq(["|", "Device", ":"]) {
            if let (Some(name), None) = (words.next(), words.next()) {
                device = name;
                return None;
            }
        }
        Some((device, line))
    });

    // ASCII rules delimit the banner, column header and body. The header's
    // final row names the metrics. Preserve indentation on the instance.
    let is_row = |(_, line): &(&str, &str)| !is_ascii_table_rule(line);
    lines.find(|line| !is_row(line));
    let header = lines
        .by_ref()
        .take_while(is_row)
        .last()
        .map_or("", |(_, line)| line.trim_matches('|'));
    let columns = |line: &str| line.bytes().filter(|&b| b == b'|').count();
    let width = columns(header);
    let mut rows = lines.take_while(is_row).map(move |(device, line)| {
        let cells = line.trim_matches('|');
        let depth = (cells.len() - cells.trim_start_matches(' ').len()) / 2;
        UtilizationRow {
            device,
            depth,
            header,
            cells,
        }
    });
    let mut root_depth = usize::MAX;
    let mut report = None;
    while let Some(row) = rows.next() {
        if columns(row.cells) != width {
            return Err(XilinxError::HlsReportParse(
                "utilization.rpt: column count mismatch".into(),
            ));
        }
        // Keep the cursor immediately after the last root. Only clients
        // requesting descendants revisit those rows or read their metrics.
        if row.depth <= root_depth {
            root_depth = row.depth;
            report = Some((row, rows.clone()));
        }
    }
    report.ok_or_else(|| XilinxError::HlsReportParse("utilization.rpt: no rows parsed".into()))
}

fn is_ascii_table_rule(line: &str) -> bool {
    line.starts_with('+')
        && line
            .chars()
            .all(|c| c == '+' || c == '-' || c.is_ascii_whitespace())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CSYNTH: &str = "<?xml version=\"1.0\"?>
<profile>
  <UserAssignments>
    <TopModelName>vadd</TopModelName>
    <Part>xcu250-figd2104-2L-e</Part>
    <TargetClockPeriod>3.333</TargetClockPeriod>
  </UserAssignments>
  <PerformanceEstimates>
    <SummaryOfTimingAnalysis>
      <EstimatedClockPeriod>2.871</EstimatedClockPeriod>
    </SummaryOfTimingAnalysis>
  </PerformanceEstimates>
</profile>";

    #[test]
    fn parses_csynth_top_fields() {
        let r = parse_csynth_xml(CSYNTH.as_bytes()).unwrap();
        assert_eq!(r.top, "vadd");
        assert_eq!(r.part, "xcu250-figd2104-2L-e");
        assert_eq!(r.target_clock_period_ns, "3.333");
        assert_eq!(r.estimated_clock_period_ns, "2.871");
        assert_eq!(r.area, None, "fixture has no AreaEstimates");
    }

    #[test]
    fn blank_preferred_fields_use_legacy_fallbacks() {
        let xml = CSYNTH
            .replace(
                "<TopModelName>vadd</TopModelName>",
                "<TopModelName> </TopModelName><TopModuleName> Add </TopModuleName>",
            )
            .replace(
                "<TargetClockPeriod>3.333</TargetClockPeriod>",
                "<TargetClockPeriod> </TargetClockPeriod>\
                 <CTargetClockPeriod>4.5</CTargetClockPeriod>",
            )
            .replace(
                "</profile>",
                r#"<Args><Arg ArgName="a"><hwRefs>
                 <hwRef interface="a_s_r"/><hwRef interface="a_peek_r"/>
                </hwRefs></Arg></Args></profile>"#,
            );
        let report = parse_csynth_xml(xml.as_bytes()).expect("legacy fields are valid fallbacks");
        assert_eq!(report.top, "Add");
        assert_eq!(report.target_clock_period_ns, "4.5");

        let graph = tapa_ir::TaskGraph::from_json(include_str!(
            "../../../../testdata/task-graph/vadd.json"
        ))
        .unwrap();
        let task = &graph.tasks[&report.top];
        for name in [report.top.as_str(), " "] {
            let (bindings, _) = port_bindings(xml.as_bytes(), name, task, |_, _| true).unwrap();
            assert_eq!(bindings["a"].peek, "a_peek_r");
        }
    }

    fn report_with_resources(resources: &str) -> Result<CsynthReport> {
        let xml = CSYNTH.replace(
            "</profile>",
            &format!("<AreaEstimates><Resources>{resources}</Resources></AreaEstimates></profile>"),
        );
        parse_csynth_xml(xml.as_bytes())
    }

    #[test]
    fn parses_csynth_area_fields() {
        let r = report_with_resources(
            "<BRAM_18K>1</BRAM_18K><DSP>2</DSP><FF>3</FF><LUT>4</LUT><URAM>5</URAM>",
        )
        .unwrap();
        assert_eq!(
            r.area,
            Some(Area {
                bram_18k: 1,
                dsp: 2,
                ff: 3,
                lut: 4,
                uram: 5,
            }),
        );
        assert_eq!(
            report_with_resources("<LUT>0</LUT>").unwrap().area,
            Some(Area::default())
        );
        assert_eq!(
            report_with_resources("<Other>12</Other>").unwrap().area,
            None
        );
    }

    #[test]
    fn csynth_area_that_is_not_a_count_is_an_error() {
        let err = report_with_resources("<LUT>lots</LUT>").unwrap_err();
        assert!(
            err.to_string().contains("`LUT` area `lots`"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn csynth_missing_field_is_typed_error() {
        let xml =
            "<profile><UserAssignments><TopModelName>k</TopModelName></UserAssignments></profile>";
        let err = parse_csynth_xml(xml.as_bytes()).unwrap_err();
        assert!(matches!(err, XilinxError::HlsReportParse(_)));
    }

    const RPT: &str = "Hierarchical Utilization Report\n\
| Device : xcu250\n\
+----------+-------+------+\n\
| Instance | LUT   | REG  |\n\
+----------+-------+------+\n\
| older    | 12    | 34   |\n\
| top      | 100   | 200  |\n\
|   sub    | 30    | 40   |\n\
+----------+-------+------+\n";

    #[test]
    fn parses_hierarchical_utilization() {
        let (root, mut descendants) = parse_utilization_rpt(RPT).unwrap();
        assert_eq!(root.device, "xcu250");
        assert_eq!(root.instance(), "top");
        assert_eq!(root.metrics()["LUT"], "100");
        assert!(matches!(
            root.area(),
            Err(XilinxError::HlsReportParse(detail)) if detail.contains("no recognized resource columns")
        ));
        let sub = descendants.next().unwrap();
        assert_eq!((sub.depth, sub.instance()), (root.depth + 1, "sub"));
        assert_eq!(sub.metrics()["REG"], "40");
        assert!(descendants.next().is_none());

        let truncated = RPT.replace("30    | 40", "30");
        assert!(matches!(
            parse_utilization_rpt(&truncated),
            Err(XilinxError::HlsReportParse(detail)) if detail == "utilization.rpt: column count mismatch"
        ));
    }

    #[test]
    fn deep_utilization_with_siblings_fits_a_small_stack() {
        use std::fmt::Write;

        let mut text = String::from("+-----+\n| Instance | LUT |\n+-----+\n");
        for i in 0..1024 {
            writeln!(text, "| {:width$}sub{i} | 1 |", "", width = 2 * i).unwrap();
        }
        text.push_str("|   sibling | 2 |\n+-----+\n");
        std::thread::Builder::new()
            .stack_size(64 * 1024)
            .spawn(move || {
                let (root, mut descendants) = parse_utilization_rpt(&text).unwrap();
                assert_eq!((root.depth, root.instance()), (0, "sub0"));
                for depth in 1..1024 {
                    let row = descendants.next().unwrap();
                    assert_eq!(row.depth, depth);
                    assert_eq!(row.instance(), format!("sub{depth}"));
                }
                let sibling = descendants.next().unwrap();
                assert_eq!((sibling.depth, sibling.instance()), (1, "sibling"));
                assert!(descendants.next().is_none());
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn parses_vivado_report_with_banner_rules() {
        const RPT: &str = "\
Copyright 1986-2022 Xilinx, Inc. All Rights Reserved.\n\
--------------------------------------------------------------------\n\
| Tool Version : Vivado v.2024.2\n\
| Device       : xcv80-lsva4737-2MHP-e-S\n\
| Design State : Optimized\n\
--------------------------------------------------------------------\n\
\n\
Utilization Design Information\n\
\n\
+----------+--------+------------+-----+------+--------+--------+------+\n\
| Instance | Module | Total LUTs | FFs | URAM | RAMB36 | RAMB18 | DSP Blocks |\n\
+----------+--------+------------+-----+------+--------+--------+------+\n\
| Add      |  (top) |        107 | 140 |    0 |      0 |      0 |          1 |\n\
|   child  |    Add |          5 |   6 |    0 |      0 |      0 |          0 |\n\
+----------+--------+------------+-----+------+--------+--------+------+\n";

        let (root, mut descendants) = parse_utilization_rpt(RPT).unwrap();
        assert_eq!(root.device, "xcv80-lsva4737-2MHP-e-S");
        assert_eq!(root.instance(), "Add");
        let metrics = root.metrics();
        assert_eq!(metrics["Total LUTs"], "107");
        assert_eq!(metrics["FFs"], "140");
        assert_eq!(metrics["DSP Blocks"], "1");
        assert_eq!(descendants.next().unwrap().instance(), "child");
    }
}
