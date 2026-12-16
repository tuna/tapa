//! Narrow parser for the kernel clock rows in a Vivado timing summary.

use crate::error::{Result, XilinxError};

/// Tolerance for matching a reported clock frequency against the requested
/// kernel frequency. Vivado reports platform clocks to three decimals, and the
/// conservative whole-MHz `--kernel_frequency` rounds, so allow ±1 MHz.
const FREQUENCY_MATCH_TOLERANCE_MHZ: f64 = 1.0;

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct KernelTiming {
    pub reported_target_period_ns: f64,
    pub reported_target_mhz: f64,
    pub wns_ns: f64,
    pub achieved_period_ns: f64,
    pub fmax_mhz: f64,
}

/// Parse the kernel clock rows from the `Clock Summary` and `Intra Clock Table`.
///
/// The report-wide timing summary can be dominated by an unrelated platform
/// clock, so the kernel result is derived only from these two clock-specific
/// rows.
///
/// `target_mhz` is the whole-MHz frequency passed to `v++ --kernel_frequency`.
/// Without the hook's clock name, use the first matching `Frequency(MHz)`
/// in report order. Its name still has to identify one complete row in
/// each table, including on shells that expose multiple platform clocks.
pub(crate) fn parse_kernel_timing_summary(report: &str, target_mhz: u32) -> Result<KernelTiming> {
    let clocks = ClockTable::read(report, "Clock Summary")?;
    let target = f64::from(target_mhz);
    let clock = clocks
        .rows()
        .find(|row| {
            clocks
                .field(row, "Frequency(MHz)")
                .is_ok_and(|freq| (freq - target).abs() <= FREQUENCY_MATCH_TOLERANCE_MHZ)
        })
        .and_then(|line| columns(line).next())
        .ok_or_else(|| {
            XilinxError::TimingSummaryParse(format!(
                "no kernel clock matching target frequency {target_mhz} MHz in `Clock Summary`"
            ))
        })?;
    Ok(TimingSummary::from_clock(report, &clocks, clock)?.kernel)
}

/// Kernel setup timing and the same report's intra-clock rows, for SLASH
/// hold and fixed-domain diagnostics. Only the kernel WNS affects Fmax.
pub(crate) struct TimingSummary<'a> {
    pub(crate) kernel: KernelTiming,
    intra: ClockTable<'a>,
}

impl<'a> TimingSummary<'a> {
    pub(crate) fn named(report: &'a str, clock: &str) -> Result<Self> {
        Self::from_clock(report, &ClockTable::read(report, "Clock Summary")?, clock)
    }

    fn from_clock(report: &'a str, clocks: &ClockTable<'_>, clock: &str) -> Result<Self> {
        let row = clocks.row(clock)?;
        let intra = ClockTable::read(report, "Intra Clock Table")?;
        let slack = intra.row(clock)?;
        let reported_target_period_ns =
            positive_finite("kernel Period(ns)", clocks.field(row, "Period(ns)")?)?;
        let reported_target_mhz = positive_finite(
            "kernel Frequency(MHz)",
            clocks.field(row, "Frequency(MHz)")?,
        )?;
        let wns_ns = finite("kernel WNS(ns)", intra.field(slack, "WNS(ns)")?)?;
        let achieved_period_ns = positive_finite(
            "kernel achieved period",
            achieved_period(reported_target_period_ns, wns_ns),
        )?;
        let fmax_mhz = positive_finite("kernel Fmax", 1000.0 / achieved_period_ns)?;

        Ok(Self {
            kernel: KernelTiming {
                reported_target_period_ns,
                reported_target_mhz,
                wns_ns,
                achieved_period_ns,
                fmax_mhz,
            },
            intra,
        })
    }

    pub(crate) fn wns(&self, clock: &str) -> Result<f64> {
        finite(
            "clock WNS(ns)",
            self.intra.field(self.intra.row(clock)?, "WNS(ns)")?,
        )
    }

    pub(crate) fn whs(&self, clock: &str) -> Result<f64> {
        finite(
            "clock WHS(ns)",
            self.intra.field(self.intra.row(clock)?, "WHS(ns)")?,
        )
    }
}

/// Vivado may leave fields blank on unrelated platform clocks. Check
/// the column count on selected rows only.
struct ClockTable<'a> {
    title: &'static str,
    header: &'a str,
    rows: std::str::Lines<'a>,
}

impl<'a> ClockTable<'a> {
    fn read(report: &'a str, title: &'static str) -> Result<Self> {
        let marker = |line: &str| line.trim().strip_prefix("| ") == Some(title);
        let mut lines = report.lines();
        if !lines.any(marker) {
            return parse_error(format!("missing `{title}` section"));
        }
        if lines.clone().any(marker) {
            return parse_error(format!("ambiguous `{title}` sections"));
        }
        let header = lines
            .by_ref()
            .take(16)
            .find(|line| {
                let mut names = columns(line);
                names.next() == Some("Clock") && names.next().is_some()
            })
            .ok_or_else(|| {
                XilinxError::TimingSummaryParse(format!("missing table header in `{title}`"))
            })?;
        lines.find(|line| line.trim().starts_with('-'));
        Ok(Self {
            title,
            header,
            rows: lines,
        })
    }

    fn rows(&self) -> impl Iterator<Item = &'a str> {
        self.rows.clone().take_while(|line| !line.trim().is_empty())
    }

    fn row(&self, clock: &str) -> Result<&'a str> {
        let title = self.title;
        let mut matching = self.rows().filter(|row| columns(row).next() == Some(clock));
        let Some(row) = matching.next() else {
            return parse_error(format!("missing `{clock}` row in `{title}`"));
        };
        if matching.next().is_some() {
            return parse_error(format!("ambiguous `{clock}` rows in `{title}`"));
        }
        let expected = columns(self.header).count();
        let found = columns(row).count();
        if expected != found {
            return parse_error(format!(
                "malformed `{clock}` row in `{title}`: expected {expected} columns, found {found}"
            ));
        }
        Ok(row)
    }

    fn field(&self, row: &str, name: &str) -> Result<f64> {
        let index = columns(self.header)
            .position(|header| header == name)
            .ok_or_else(|| XilinxError::TimingSummaryParse(format!("missing `{name}` column")))?;
        let value = columns(row).nth(index).ok_or_else(|| {
            XilinxError::TimingSummaryParse(format!("missing value for `{name}` column"))
        })?;
        value.parse::<f64>().map_err(|_| {
            XilinxError::TimingSummaryParse(format!("invalid `{name}` value `{value}`"))
        })
    }
}

fn columns(line: &str) -> impl Iterator<Item = &str> {
    line.split("  ")
        .map(str::trim)
        .filter(|column| !column.is_empty())
}

// Subtract whole picoseconds exactly. A rounding error in 2.123 - (-8.117)
// otherwise lowers a 97,656,250 Hz clock by one Hz. Keep finer measurements.
fn achieved_period(period: f64, slack: f64) -> f64 {
    let picoseconds = |ns: f64| {
        let ps = (ns * 1000.0).round();
        // Two integers of magnitude at most 2^52 have an exact f64 sum.
        (ps.abs() <= f64::EPSILON.recip() && (ps / 1000.0).to_bits() == ns.to_bits()).then_some(ps)
    };
    match (picoseconds(period), picoseconds(slack)) {
        (Some(target), Some(wns)) => (target - wns) / 1000.0,
        _ => period - slack,
    }
}

fn finite(label: &str, value: f64) -> Result<f64> {
    if value.is_finite() {
        Ok(value)
    } else {
        parse_error(format!("{label} must be finite, got `{value}`"))
    }
}

fn positive_finite(label: &str, value: f64) -> Result<f64> {
    if value.is_finite() && value > 0.0 {
        Ok(value)
    } else {
        parse_error(format!(
            "{label} must be finite and positive, got `{value}`"
        ))
    }
}

fn parse_error<T>(detail: String) -> Result<T> {
    Err(XilinxError::TimingSummaryParse(detail))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(period: &str, frequency: &str, kernel_wns: &str) -> String {
        format!(
            "
| Design Timing Summary
| ---------------------

WNS(ns)      TNS(ns)
-------      -------
-9.000       -10.000

| Clock Summary
| -------------

Clock   Waveform(ns)         Period(ns)      Frequency(MHz)
-----   ------------         ----------      --------------
ap_clk  {{0.000 1.250}}        {period}           {frequency}
other   {{0.000 0.500}}        1.000           1000.000

| Intra Clock Table
| -----------------

Clock             WNS(ns)      TNS(ns)
-----             -------      -------
ap_clk             {kernel_wns}       -604.935
other               0.500         0.000

| Inter Clock Table
| -----------------
"
        )
    }

    #[test]
    fn parses_kernel_rows_instead_of_global_wns() {
        let timing = parse_kernel_timing_summary(&report("2.500", "400.000", "-0.173"), 400)
            .expect("valid timing summary");
        assert!((timing.reported_target_period_ns - 2.5).abs() < 1e-12);
        assert!((timing.reported_target_mhz - 400.0).abs() < 1e-12);
        assert!((timing.wns_ns - (-0.173)).abs() < 1e-12);
        assert!((timing.achieved_period_ns - 2.673).abs() < 1e-12);
        assert!((timing.fmax_mhz - (1000.0 / 2.673)).abs() < 1e-12);
    }

    #[test]
    fn positive_slack_reduces_achieved_period() {
        let timing = parse_kernel_timing_summary(&report("2.500", "400.000", "0.200"), 400)
            .expect("valid timing summary");
        assert!((timing.achieved_period_ns - 2.3).abs() < 1e-12);
        assert!((timing.fmax_mhz - (1000.0 / 2.3)).abs() < 1e-12);
    }

    #[test]
    fn slack_preserves_integer_frequency_boundaries() {
        for (wns, expected_hz) in [("-8.117", 97_656_250.0), ("-8.1170000001", 97_656_249.0)] {
            let timing =
                parse_kernel_timing_summary(&report("2.123", "471.032", wns), 471).unwrap();
            assert_eq!((1e9 / timing.achieved_period_ns).floor(), expected_hz);
        }
    }

    #[test]
    fn rejects_missing_or_ambiguous_kernel_rows() {
        // No clock at the target frequency: the parser cannot identify the
        // kernel clock.
        let no_match = report("2.500", "400.000", "-0.173").replace("ap_clk", "kernel_clk");
        parse_kernel_timing_summary(&no_match, 500).expect_err("unmatched target must fail");

        let duplicate_clock = report("2.500", "400.000", "-0.173").replace(
            "other   {0.000 0.500}        1.000           1000.000",
            "ap_clk  {0.000 0.500}        1.000           1000.000",
        );
        parse_kernel_timing_summary(&duplicate_clock, 400)
            .expect_err("duplicate Clock Summary row must fail");

        let duplicate_intra = report("2.500", "400.000", "-0.173").replace(
            "other               0.500         0.000",
            "ap_clk              0.500         0.000",
        );
        parse_kernel_timing_summary(&duplicate_intra, 400)
            .expect_err("duplicate Intra Clock row must fail");
    }

    #[test]
    fn identifies_kernel_clock_by_frequency_on_non_ap_clk_platforms() {
        // Alveo shell platforms name the kernel clock `clk_kernel_00_unbuffered_net`
        // and expose many unrelated platform clocks. The parser must pick the one
        // whose reported frequency matches the requested target.
        let alveo = "
| Design Timing Summary
| ---------------------

WNS(ns)      TNS(ns)
-------      -------
-1.548       -127819.555

| Clock Summary
| -------------

Clock                          Waveform(ns)         Period(ns)      Frequency(MHz)
-----                          ------------         ----------      --------------
io_clk_freerun_00_clk_p        {0.000 5.000}        10.000          100.000
clk_kernel_00_unbuffered_net   {0.000 1.500}        3.000           333.333
clk_kernel_01_unbuffered_net   {0.000 1.000}        2.000           500.000
hbm_aclk                       {0.000 1.111}        2.222           450.000

| Intra Clock Table
| -----------------

Clock                          WNS(ns)      TNS(ns)
-----                          -------      -------
clk_kernel_00_unbuffered_net   -1.548       -127819.555
clk_kernel_01_unbuffered_net   0.445        0.000

| Inter Clock Table
| -----------------
";
        let timing = parse_kernel_timing_summary(alveo, 333).expect("alveo parse");
        assert!((timing.reported_target_period_ns - 3.0).abs() < 1e-9);
        assert!((timing.reported_target_mhz - 333.333).abs() < 1e-3);
        assert!((timing.wns_ns - (-1.548)).abs() < 1e-9);
        assert!((timing.achieved_period_ns - 4.548).abs() < 1e-9);
        assert!((timing.fmax_mhz - (1000.0 / 4.548)).abs() < 1e-9);
    }

    #[test]
    fn rejects_invalid_source_values_and_denominator() {
        // Use the matching target so value validation is the thing under test,
        // not clock identification.
        for invalid in ["0", "-1", "NaN", "inf"] {
            assert!(
                parse_kernel_timing_summary(&report(invalid, "400.000", "-0.173"), 400).is_err(),
                "period {invalid} must fail",
            );
            assert!(
                parse_kernel_timing_summary(&report("2.500", invalid, "-0.173"), 400).is_err(),
                "frequency {invalid} must fail",
            );
        }
        for invalid in ["NaN", "inf", "-inf"] {
            assert!(
                parse_kernel_timing_summary(&report("2.500", "400.000", invalid), 400).is_err(),
                "WNS {invalid} must fail",
            );
        }
        for wns in ["2.500", "3.000"] {
            assert!(
                parse_kernel_timing_summary(&report("2.500", "400.000", wns), 400).is_err(),
                "nonpositive achieved period from WNS {wns} must fail",
            );
        }
    }

    #[test]
    fn rejects_duplicate_sections() {
        let one = report("2.500", "400.000", "-0.173");
        let duplicate = format!("{one}\n{one}");
        parse_kernel_timing_summary(&duplicate, 400).expect_err("duplicate sections fail");
    }
}
