//! IMDTabler — port of `src/server/util/imdtabler.py`, the Python conversion
//! of ethomas997/IMDTabler 1.4 (upstream commit cc2ad702). The Python server
//! used to shell out to `IMDTabler.jar`; since that commit both implementations
//! compute the table in-process, and so does this one.

use serde_json::{json, Value};

/// Version string shown above the table (`imdtabler.VERSION_STR`).
pub const VERSION_STR: &str = "IMDTabler Version 1.4";

const MIN_DISP_FREQ: i64 = 5100;
const MAX_DISP_FREQ: i64 = 6099;
const MIN_FREQ_SEP: i64 = 35; // minimum frequency separation for warning
const RATING_MAX_VALUE: i64 = 100; // top value for ratings
const RATING_DIFF_LIMIT: i64 = 35; // difference values below this lower the rating
const MAX_DIFF_VALUE: i64 = MAX_DISP_FREQ * 2; // initial value when finding minimum differences

/// Upper bound on frequencies accepted for an IMDTabler query
/// (`RHUI.IMDTABLER_MAX_FREQS`).
pub const MAX_FREQS: usize = 99;

/// A table of the IMD values for a list of frequencies (integers).
pub struct ImdTable {
    freqs: Vec<i64>,
}

impl ImdTable {
    pub fn new(freqs: Vec<i64>) -> Self {
        ImdTable { freqs }
    }

    fn imd_value(&self, row: usize, col: usize) -> i64 {
        self.freqs[row] * 2 - self.freqs[col]
    }

    fn is_shown(&self, row: usize, col: usize) -> bool {
        let value = self.imd_value(row, col);
        row != col && (MIN_DISP_FREQ..=MAX_DISP_FREQ).contains(&value)
    }

    /// The frequency nearest to the given IMD value (the first one if there is
    /// more than one).
    fn nearest_freq(&self, value: i64) -> i64 {
        let nearest = *self
            .freqs
            .iter()
            .min_by_key(|&&f| (value - f).abs())
            .expect("ImdTable needs at least one frequency");
        if (value - nearest).abs() < MAX_DIFF_VALUE {
            nearest
        } else {
            self.freqs[0]
        }
    }

    /// (row, col, IMD value, difference from nearest frequency, nearest
    /// frequency) for every cell that shows a value, in row-major order
    /// (`_shown_cells`).
    fn shown_cells(&self) -> Vec<(usize, usize, i64, i64, i64)> {
        let n = self.freqs.len();
        let mut out = Vec::new();
        for row in 0..n {
            for col in 0..n {
                if self.is_shown(row, col) {
                    let value = self.imd_value(row, col);
                    let nearest = self.nearest_freq(value);
                    out.push((row, col, value, (value - nearest).abs(), nearest));
                }
            }
        }
        out
    }

    /// The IMD rating (100 is best).
    pub fn get_rating(&self) -> i64 {
        let total: i64 = self
            .shown_cells()
            .iter()
            .filter(|&&(_, _, _, diff, _)| diff < RATING_DIFF_LIMIT)
            .map(|&(_, _, _, diff, _)| (RATING_DIFF_LIMIT - diff).pow(2))
            .sum();
        RATING_MAX_VALUE - total / 5 / self.freqs.len() as i64
    }

    /// The smallest difference between any two of the frequencies.
    pub fn get_min_separation(&self) -> i64 {
        let mut freqs = self.freqs.clone();
        freqs.sort_unstable();
        let mut best = MAX_DIFF_VALUE;
        for pair in freqs.windows(2) {
            let diff = pair[1] - pair[0];
            if diff < best {
                best = diff;
            }
        }
        best
    }

    fn info_str(value: i64, diff: i64, nearest: i64) -> String {
        format!("{} is {}MHz away from {}", value, diff, nearest)
    }

    /// The background colour for a difference value (lower is more red), or
    /// None if not coloured.
    fn color_str(diff: i64) -> Option<String> {
        if diff >= RATING_DIFF_LIMIT {
            return None;
        }
        let g = 255 - (RATING_DIFF_LIMIT - diff) * 150 / RATING_DIFF_LIMIT;
        Some(format!("#FF{:02x}{:02x}", g, g))
    }

    fn header_cell_html(freq: i64) -> String {
        format!("<td align=\"center\"><b><i>{}</i></b></td>", freq)
    }

    fn value_cell_html(value: i64, diff: i64, nearest: i64) -> String {
        let bgcolor = match Self::color_str(diff) {
            Some(color) => format!(" bgcolor=\"{}\"", color),
            None => String::new(),
        };
        format!(
            "<td align=\"center\" title=\"{}\"{}>{}</td>",
            Self::info_str(value, diff, nearest),
            bgcolor,
            value
        )
    }

    /// A cell with nothing shown in it (other than the value, if not zero, when
    /// the mouse is over it).
    fn blank_cell_html(value: i64) -> String {
        if value != 0 {
            format!("<td align=\"center\" title=\"{}\"></td>", value)
        } else {
            "<td align=\"center\"></td>".to_string()
        }
    }

    fn row_html(cells: &[String]) -> String {
        let mut out = String::from("    <tr>\n");
        for cell in cells {
            out.push_str("      ");
            out.push_str(cell);
            out.push('\n');
        }
        out.push_str("    </tr>\n");
        out
    }

    /// The table as HTML, followed by the rating and a line for each coloured
    /// cell.
    pub fn to_html(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        let separation = self.get_min_separation();
        if separation < MIN_FREQ_SEP {
            parts.push(format!(
                "<b>Warning:  Minimum separation for entered frequencies is {}MHz</b><br><br>",
                separation
            ));
        }
        parts.push("<table border=\"1\" cellpadding=\"8\">\n  <tbody>\n".to_string());
        let mut header = vec![Self::blank_cell_html(0)];
        for &freq in &self.freqs {
            header.push(Self::header_cell_html(freq));
        }
        parts.push(Self::row_html(&header));

        let n = self.freqs.len();
        let mut info_lines = String::new();
        for row in 0..n {
            let mut row_cells = vec![Self::header_cell_html(self.freqs[row])];
            for col in 0..n {
                if self.is_shown(row, col) {
                    let value = self.imd_value(row, col);
                    let nearest = self.nearest_freq(value);
                    let diff = (value - nearest).abs();
                    row_cells.push(Self::value_cell_html(value, diff, nearest));
                    if diff < RATING_DIFF_LIMIT {
                        info_lines.push_str(&Self::info_str(value, diff, nearest));
                        info_lines.push_str("<br>\n");
                    }
                } else {
                    let value = if row != col {
                        self.imd_value(row, col)
                    } else {
                        0
                    };
                    row_cells.push(Self::blank_cell_html(value));
                }
            }
            parts.push(Self::row_html(&row_cells));
        }
        parts.push("  </tbody>\n</table>\n<br>\n".to_string());
        parts.push(format!(
            "IMD rating ({}=best): {}<br><br>",
            RATING_MAX_VALUE,
            self.get_rating()
        ));
        parts.push(info_lines);
        parts.concat()
    }
}

/// `RHUI.imdtabler_freq_args`: validated integer strings — non-numeric entries
/// are ignored, zero/negative entries dropped, the list capped at MAX_FREQS.
pub fn args_from_tokens(tokens: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for token in tokens {
        if let Ok(value) = token.trim().parse::<i64>() {
            if value > 0 {
                out.push(value.to_string());
            }
        }
    }
    if out.len() > MAX_FREQS {
        tracing::info!(
            "Limiting IMDTabler query from {} to {} frequencies",
            out.len(),
            MAX_FREQS
        );
        out.truncate(MAX_FREQS);
    }
    out
}

/// The `imdtabler_data` payload for an already-validated frequency list
/// (`RHUI.emit_imdtabler_data`).
pub fn data_payload(args: &[String], version_str: Option<&str>) -> Value {
    let table_data = if args.len() > 2 {
        let freqs: Vec<i64> = args.iter().filter_map(|s| s.parse::<i64>().ok()).collect();
        Value::String(ImdTable::new(freqs).to_html())
    } else {
        Value::Null
    };
    json!({
        "freq_list": args.join(" "),
        "table_data": table_data,
        "version_str": version_str,
    })
}

/// `RHUI.get_profile_freqs`: the current profile frequencies for the active
/// seats, duplicates removed in order, zero/negative entries dropped.
pub fn profile_freqs(freqs: &[i64], num_nodes: usize) -> Vec<i64> {
    let mut out: Vec<i64> = Vec::new();
    for &freq in freqs.iter().take(num_nodes) {
        if freq > 0 && !out.contains(&freq) {
            out.push(freq);
        }
    }
    out
}

fn current_profile_freqs(state: &crate::state::SharedState) -> Vec<i64> {
    let freqs: Vec<i64> = crate::db::with_db(state, |conn| {
        let profile_id = crate::db::current_profile_id(conn);
        crate::db::profile_frequencies(conn, profile_id)
            .into_iter()
            .map(|(_, _, freq)| freq)
            .collect()
    });
    profile_freqs(&freqs, state.node_count())
}

/// `RHUI.emit_imdtabler_page`: the page payload for the current profile.
pub fn page_payload(state: &crate::state::SharedState) -> Value {
    let args: Vec<String> = current_profile_freqs(state)
        .into_iter()
        .map(|freq| freq.to_string())
        .collect();
    data_payload(&args, Some(VERSION_STR))
}

/// `RHUI.emit_imdtabler_rating`: the rating payload for the current profile.
/// The rating is a string (the page needs one, so that zero is shown), or
/// null when fewer than three frequencies are set.
pub fn rating_payload(state: &crate::state::SharedState) -> Value {
    let freqs = current_profile_freqs(state);
    let imd_rating = if freqs.len() > 2 {
        Value::String(ImdTable::new(freqs).get_rating().to_string())
    } else {
        Value::Null
    };
    json!({ "imd_rating": imd_rating })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// src/tests/test_imdtabler.py::TABLE_HTML
    const TABLE_HTML: &str = r##"<b>Warning:  Minimum separation for entered frequencies is 10MHz</b><br><br><table border="1" cellpadding="8">
  <tbody>
    <tr>
      <td align="center"></td>
      <td align="center"><b><i>5800</i></b></td>
      <td align="center"><b><i>5810</i></b></td>
      <td align="center"><b><i>6000</i></b></td>
    </tr>
    <tr>
      <td align="center"><b><i>5800</i></b></td>
      <td align="center"></td>
      <td align="center" title="5790 is 10MHz away from 5800" bgcolor="#FF9494">5790</td>
      <td align="center" title="5600 is 200MHz away from 5800">5600</td>
    </tr>
    <tr>
      <td align="center"><b><i>5810</i></b></td>
      <td align="center" title="5820 is 10MHz away from 5810" bgcolor="#FF9494">5820</td>
      <td align="center"></td>
      <td align="center" title="5620 is 180MHz away from 5800">5620</td>
    </tr>
    <tr>
      <td align="center"><b><i>6000</i></b></td>
      <td align="center" title="6200"></td>
      <td align="center" title="6190"></td>
      <td align="center"></td>
    </tr>
  </tbody>
</table>
<br>
IMD rating (100=best): 17<br><br>5790 is 10MHz away from 5800<br>
5820 is 10MHz away from 5810<br>
"##;

    #[test]
    fn rating_matches_upstream_cases() {
        for (freqs, rating) in [
            (vec![5658, 5695, 5760, 5800, 5880, 5917], 29),
            (vec![5645, 5685, 5760, 5805, 5905, 5945], 67),
            (vec![5658, 5695, 5732, 5769, 5806, 5843, 5880, 5917], -635),
            (vec![5800, 5810, 5830], -43),
        ] {
            assert_eq!(
                ImdTable::new(freqs.clone()).get_rating(),
                rating,
                "{:?}",
                freqs
            );
        }
    }

    #[test]
    fn html_matches_upstream_fixture() {
        assert_eq!(ImdTable::new(vec![5800, 5810, 6000]).to_html(), TABLE_HTML);
    }

    #[test]
    fn no_warning_when_separation_is_wide_enough() {
        assert!(ImdTable::new(vec![5658, 5695, 5760])
            .to_html()
            .starts_with("<table"));
    }

    #[test]
    fn freq_args_drop_invalid_entries_and_cap_the_count() {
        let tokens: Vec<String> = ["5800", "x", "-5800", "0", " 5810 ", "5810.5"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(args_from_tokens(&tokens), vec!["5800", "5810"]);
        let many: Vec<String> = (1..=120).map(|i| format!("{}", 5000 + i)).collect();
        assert_eq!(args_from_tokens(&many).len(), MAX_FREQS);
    }

    #[test]
    fn data_payload_needs_three_frequencies_for_a_table() {
        let two = data_payload(&["5800".into(), "5810".into()], None);
        assert_eq!(two["freq_list"], "5800 5810");
        assert!(two["table_data"].is_null());
        assert!(two["version_str"].is_null());
        let three = data_payload(
            &["5800".into(), "5810".into(), "5830".into()],
            Some(VERSION_STR),
        );
        assert!(three["table_data"]
            .as_str()
            .unwrap()
            .contains("IMD rating (100=best): -43<"));
        assert_eq!(three["version_str"], VERSION_STR);
    }

    #[test]
    fn profile_freqs_dedupe_and_drop_zero() {
        let freqs = [5658, 5695, 5760, 5800, 5880, 5917, 0, 5917];
        assert_eq!(
            profile_freqs(&freqs, 8),
            vec![5658, 5695, 5760, 5800, 5880, 5917]
        );
        // only the active seats count (the slice [:num_nodes])
        assert_eq!(profile_freqs(&freqs, 2), vec![5658, 5695]);
    }
}
