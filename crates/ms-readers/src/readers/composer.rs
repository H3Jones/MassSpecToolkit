//! Reader for Composer assigned mass-list CSV exports.
//!
//! Each data row is parsed in two stages:
//!
//! 1. [`RawComposerRow`]: the text fields located by header name, unvalidated.
//! 2. [`ComposerRow`]: a measured peak plus a validated [`Assignment`], built by
//!    [`ComposerRow::from_raw`].
//!
//! Derived columns (Class, atom counts, ppm/mDa error) are ignored; they are
//! recalculated from the formula. The DBE column (the ion's DBE) is checked on
//! every row.
//!
//! Polarity is not recorded in the file. The caller either supplies it
//! ([`PolarityMode::Known`]) or lets the reader infer it ([`PolarityMode::Infer`]):
//! a `[H]` row's DBE differs from the neutral's by -0.5 for `[M+H]+` and +0.5
//! for `[M-H]-`, and a radical's assigned m/z differs by two electron masses.
//! Either way every row is checked against the polarity, and a row that only
//! fits the other polarity is reported as [`ComposerRowError::PolarityMismatch`].

use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read},
};

use ms_core::{
    assignment::{Adduct, AdductError, AdductTerm, AdductTermSign, Assignment},
    formula::Formula,
    ion::Charge,
    parser::FormulaParseError,
    run::{PeakAssignments, PeakColumns, Polarity, Run, RunError, SourceInfo},
};

// 1e-6 seems reasonable however have seen some rounding differences
const DEFAULT_MZ_CHECK_TOLERANCE_MZ: f64 = 2e-6;

/// How the ion polarity is determined.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolarityMode {
    /// Every row must fit this polarity.
    Known(Polarity),
    /// Taken from the first row that fits only one polarity; every row must
    /// then fit it. Rows that fit both are held until a decisive row is found.
    Infer,
}

impl From<Polarity> for PolarityMode {
    fn from(polarity: Polarity) -> Self {
        Self::Known(polarity)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ComposerReadOptions {
    pub source_id: String,
    pub filename: String,
    pub polarity: PolarityMode,
    /// Maximum allowed difference between our calculated m/z and the file's
    /// "Assigned m/z", in m/z.
    pub mz_check_tolerance_mz: f64,
}

impl Default for ComposerReadOptions {
    fn default() -> Self {
        Self {
            source_id: String::new(),
            filename: String::new(),
            polarity: PolarityMode::Infer,
            mz_check_tolerance_mz: DEFAULT_MZ_CHECK_TOLERANCE_MZ,
        }
    }
}

impl ComposerReadOptions {
    /// Uses the filename as the source ID. Accepts a [`Polarity`] (known) or a
    /// [`PolarityMode`].
    pub fn new(filename: impl Into<String>, polarity: impl Into<PolarityMode>) -> Self {
        let filename = filename.into();
        Self {
            source_id: filename.clone(),
            filename,
            polarity: polarity.into(),
            mz_check_tolerance_mz: DEFAULT_MZ_CHECK_TOLERANCE_MZ,
        }
    }
}

/// Column positions resolved from the header line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ComposerColumns {
    peak_id: usize,
    mz: usize,
    intensity: usize,
    assigned_mz: usize,
    formula: usize,
    adduct: usize,
    dbe: usize,
    column_count: usize,
}

impl ComposerColumns {
    /// Finds required columns by (trimmed) header name: `Peak #`, `Peak m/z`,
    /// `Intensity`, `Assigned m/z`, `Formula`, `Adduct`, `DBE`. Returns
    /// [`ComposerReadError::MissingColumn`] for the first one not present.
    fn from_header(header: &str) -> Result<Self, ComposerReadError> {
        let names: Vec<&str> = header.split(',').map(str::trim).collect();

        let required = |name: &'static str| {
            names
                .iter()
                .position(|&column| column == name)
                .ok_or(ComposerReadError::MissingColumn(name))
        };

        Ok(Self {
            peak_id: required("Peak #")?,
            mz: required("Peak m/z")?,
            intensity: required("Intensity")?,
            assigned_mz: required("Assigned m/z")?,
            formula: required("Formula")?,
            adduct: required("Adduct")?,
            dbe: required("DBE")?,
            column_count: names.len(),
        })
    }
}

/// One data row's fields, borrowed from the line and trimmed. No validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawComposerRow<'a> {
    pub peak_id: &'a str,
    pub mz: &'a str,
    pub intensity: &'a str,
    pub assigned_mz: &'a str,
    /// e.g. `C23 13C1 H38 [H]`.
    pub formula: &'a str,
    /// e.g. `H`, or empty for a radical ion.
    pub adduct: &'a str,
    /// The ion's DBE, e.g. `4.5`.
    pub dbe: &'a str,
}

impl<'a> RawComposerRow<'a> {
    fn split(line: &'a str, columns: &ComposerColumns) -> Result<Self, ComposerRowError> {
        let fields: Vec<&str> = line.split(',').map(str::trim).collect();
        if fields.len() != columns.column_count {
            return Err(ComposerRowError::ColumnCount {
                expected: columns.column_count,
                actual: fields.len(),
            });
        }
        Ok(Self {
            peak_id: fields[columns.peak_id],
            mz: fields[columns.mz],
            intensity: fields[columns.intensity],
            assigned_mz: fields[columns.assigned_mz],
            formula: fields[columns.formula],
            adduct: fields[columns.adduct],
            dbe: fields[columns.dbe],
        })
    }
}

/// A validated row: measured peak values and its single assignment.
#[derive(Clone, Debug, PartialEq)]
pub struct ComposerRow {
    pub peak_id: u64,
    pub mz: f64,
    pub intensity: f64,
    pub assignment: Assignment,
}

impl ComposerRow {
    /// Validates numbers, normalizes the formula, builds the ion and adduct for
    /// `polarity`, and cross-checks the ion against `raw.dbe` and
    /// `raw.assigned_mz`.
    pub fn from_raw(
        raw: &RawComposerRow<'_>,
        polarity: Polarity,
        mz_check_tolerance_mz: f64,
    ) -> Result<Self, ComposerRowError> {
        let peak_id = raw
            .peak_id
            .parse::<u64>()
            .map_err(|_| ComposerRowError::InvalidNumber {
                column: "Peak #",
                value: raw.peak_id.to_string(),
            })?;

        let mz = raw
            .mz
            .parse::<f64>()
            .map_err(|_| ComposerRowError::InvalidNumber {
                column: "Peak m/z",
                value: raw.mz.to_string(),
            })?;

        let intensity =
            raw.intensity
                .parse::<f64>()
                .map_err(|_| ComposerRowError::InvalidNumber {
                    column: "Intensity",
                    value: raw.intensity.to_string(),
                })?;

        let assigned_mz =
            raw.assigned_mz
                .parse::<f64>()
                .map_err(|_| ComposerRowError::InvalidNumber {
                    column: "Assigned m/z",
                    value: raw.assigned_mz.to_string(),
                })?;

        let file_dbe = raw
            .dbe
            .parse::<f64>()
            .map_err(|_| ComposerRowError::InvalidNumber {
                column: "DBE",
                value: raw.dbe.to_string(),
            })?;

        // parse the formula and adduct
        let (neutral, adduct) = split_adduct_suffix(raw.formula)?;

        // check if the adduct in the raw row matches the expected adduct
        check_adduct_mismatch(raw, adduct)?;

        let assignment: Assignment = build_assignment(neutral, adduct, polarity)?;

        let calculated_dbe = assignment.ion().formula().dbe();
        // Ion DBEs are multiples of 0.5, which f64 represents exactly.
        if calculated_dbe != file_dbe {
            return Err(ComposerRowError::DbeMismatch {
                file: file_dbe,
                calculated: calculated_dbe,
            });
        }

        //validate our assignment against the assigned m/z
        let calculated = assignment.ion().mass_to_charge();
        if (calculated - assigned_mz).abs() > mz_check_tolerance_mz {
            return Err(ComposerRowError::AssignedMzMismatch {
                file: assigned_mz,
                calculated,
            });
        }

        Ok(Self {
            peak_id,
            mz,
            intensity,
            assignment: assignment,
        })
    }
}

/// Splits `C21 H34 [H]` into (`C21 H34`, Some(`H`)); no bracket gives `None`.
fn split_adduct_suffix(formula: &str) -> Result<(&str, Option<&str>), ComposerRowError> {
    // take the last bracketed part as the adduct, if present
    if let Some(pos) = formula.rfind('[') {
        if formula.ends_with(']') {
            let body = &formula[..pos].trim();
            let adduct = &formula[pos + 1..formula.len() - 1];
            return Ok((body, Some(adduct)));
        }
    }
    Ok((formula, None))
}

fn check_adduct_mismatch(
    raw: &RawComposerRow<'_>,
    adduct: Option<&str>,
) -> Result<(), ComposerRowError> {
    if adduct.unwrap_or("") != raw.adduct {
        return Err(ComposerRowError::AdductMismatch {
            formula: raw.formula.to_string(),
            column: raw.adduct.to_string(),
        });
    }
    Ok(())
}

/// Builds the ion (neutral + adduct, charge ±1 from polarity) and its assignment.
/// No adduct implies a radical ion: the neutral formula with an empty adduct.
/// `[H]` is added in positive mode (`[M+H]+`) and removed in negative mode
/// (`[M-H]-`); any other adduct is always added (`[M+Na]+`, `[M+Cl]-`).
fn build_assignment(
    neutral: &str,
    adduct: Option<&str>,
    polarity: Polarity,
) -> Result<Assignment, ComposerRowError> {
    let neutral_formula = Formula::parse(neutral)?;
    let adduct_formula = if let Some(adduct) = adduct {
        Some(Formula::parse(adduct)?)
    } else {
        None
    };

    let one = std::num::NonZeroU8::MIN;
    let charge = match polarity {
        Polarity::Positive => Charge::Positive(one),
        Polarity::Negative => Charge::Negative(one),
    };
    let sign = match (adduct, polarity) {
        (Some("H"), Polarity::Negative) => AdductTermSign::Remove,
        _ => AdductTermSign::Add,
    };

    let adduct = adduct_formula
        .map(|formula| Adduct::new(1, vec![AdductTerm::new(sign, 1, formula)?]))
        .transpose()?;
    Ok(Assignment::from_neutral(neutral_formula, adduct, charge)?)
}

/// Reads a Composer export into a flat [`Run`] with candidate assignments per peak.
///
/// Rows sharing a source `Peak #` become candidates for one peak and must agree
/// exactly on measured m/z and intensity. Peaks follow first-occurrence order;
/// candidates retain file order. The polarity used (known or inferred) is
/// carried by each assignment's ion charge.
pub fn read<R: Read>(input: R, options: &ComposerReadOptions) -> Result<Run, ComposerReadError> {
    let mut lines = BufReader::new(input).lines();
    let header = lines.next().ok_or(ComposerReadError::MissingHeader)??;
    let columns = ComposerColumns::from_header(header.trim_start_matches('\u{feff}'))?;
    let tolerance = options.mz_check_tolerance_mz;

    let mut polarity = match options.polarity {
        PolarityMode::Known(polarity) => Some(polarity),
        PolarityMode::Infer => None,
    };
    // Rows that fit both polarities, held until a decisive row is found.
    let mut pending: Vec<(usize, String)> = Vec::new();

    let mut peak_id = Vec::new();
    let mut peaks = PeakColumns::default();
    let mut peak_rows: HashMap<u64, usize> = HashMap::new();
    let mut candidates: Vec<Vec<Assignment>> = Vec::new();
    let mut push = |row: ComposerRow| -> Result<(), ComposerRowError> {
        if let Some(&index) = peak_rows.get(&row.peak_id) {
            for (column, expected, found) in [
                ("Peak m/z", peaks.mz[index], row.mz),
                ("Intensity", peaks.intensity[index], row.intensity),
            ] {
                if expected != found {
                    return Err(ComposerRowError::ConflictingPeakData {
                        peak_id: row.peak_id,
                        column,
                        expected,
                        found,
                    });
                }
            }
            candidates[index].push(row.assignment);
        } else {
            peak_rows.insert(row.peak_id, peak_id.len());
            peak_id.push(row.peak_id);
            peaks.mz.push(row.mz);
            peaks.intensity.push(row.intensity);
            candidates.push(vec![row.assignment]);
        }
        Ok(())
    };
    let row_error = |line: usize| move |source| ComposerReadError::Row { line, source };

    for (index, line) in lines.enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let line_number = index + 2;
        let raw = RawComposerRow::split(&line, &columns).map_err(row_error(line_number))?;

        if let Some(polarity) = polarity {
            push(row_with_polarity(&raw, polarity, tolerance).map_err(row_error(line_number))?)
                .map_err(row_error(line_number))?;
            continue;
        }
        match infer_row_polarity(&raw, tolerance).map_err(row_error(line_number))? {
            Some((inferred, row)) => {
                polarity = Some(inferred);
                for (pending_line, pending_text) in pending.drain(..) {
                    let pending_raw = RawComposerRow::split(&pending_text, &columns)
                        .map_err(row_error(pending_line))?;
                    push(
                        row_with_polarity(&pending_raw, inferred, tolerance)
                            .map_err(row_error(pending_line))?,
                    )
                    .map_err(row_error(pending_line))?;
                }
                push(row).map_err(row_error(line_number))?;
            }
            None => pending.push((line_number, line)),
        }
    }
    if !pending.is_empty() {
        return Err(ComposerReadError::AmbiguousPolarity);
    }

    let mut assignments = PeakAssignments::new();
    for peak_candidates in candidates {
        assignments.push_peak(peak_candidates);
    }

    let source = SourceInfo {
        source_id: options.source_id.clone(),
        filename: options.filename.clone(),
        reader_format: "composer".to_owned(),
        rt_unit: None,
    };
    Ok(Run::flat(source, peak_id, peaks)?.with_assignments(assignments)?)
}

fn opposite(polarity: Polarity) -> Polarity {
    match polarity {
        Polarity::Positive => Polarity::Negative,
        Polarity::Negative => Polarity::Positive,
    }
}

/// Builds the row for `polarity`. If that fails but the opposite polarity fits,
/// reports [`ComposerRowError::PolarityMismatch`] instead of the raw check
/// failure. The second attempt only runs on the error path.
fn row_with_polarity(
    raw: &RawComposerRow<'_>,
    polarity: Polarity,
    tolerance: f64,
) -> Result<ComposerRow, ComposerRowError> {
    ComposerRow::from_raw(raw, polarity, tolerance).map_err(|error| {
        let found = opposite(polarity);
        match ComposerRow::from_raw(raw, found, tolerance) {
            Ok(_) => ComposerRowError::PolarityMismatch {
                expected: polarity,
                found,
            },
            Err(_) => error,
        }
    })
}

/// Returns the polarity and row when exactly one polarity fits, `None` when
/// both fit, and the positive-polarity error when neither does.
fn infer_row_polarity(
    raw: &RawComposerRow<'_>,
    tolerance: f64,
) -> Result<Option<(Polarity, ComposerRow)>, ComposerRowError> {
    match (
        ComposerRow::from_raw(raw, Polarity::Positive, tolerance),
        ComposerRow::from_raw(raw, Polarity::Negative, tolerance),
    ) {
        (Ok(row), Err(_)) => Ok(Some((Polarity::Positive, row))),
        (Err(_), Ok(row)) => Ok(Some((Polarity::Negative, row))),
        (Ok(_), Ok(_)) => Ok(None),
        (Err(error), Err(_)) => Err(error),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ComposerReadError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("missing header line")]
    MissingHeader,
    #[error("missing column {0:?}")]
    MissingColumn(&'static str),
    #[error("line {line}: {source}")]
    Row {
        line: usize,
        source: ComposerRowError,
    },
    #[error(
        "polarity could not be inferred: every row fits both polarities; \
         use PolarityMode::Known or a tighter m/z tolerance"
    )]
    AmbiguousPolarity,
    #[error(transparent)]
    Run(#[from] RunError),
}

#[derive(Debug, thiserror::Error)]
pub enum ComposerRowError {
    #[error(
        "source peak ID {peak_id} has conflicting {column}: expected {expected}, found {found}"
    )]
    ConflictingPeakData {
        peak_id: u64,
        column: &'static str,
        expected: f64,
        found: f64,
    },
    #[error("expected {expected} columns, found {actual}")]
    ColumnCount { expected: usize, actual: usize },
    #[error("invalid {column}: {value:?}")]
    InvalidNumber { column: &'static str, value: String },
    #[error("invalid formula: {0}")]
    Formula(#[from] FormulaParseError),
    /// The `[X]` formula suffix and the Adduct column disagree.
    #[error("formula adduct {formula:?} disagrees with Adduct column {column:?}")]
    AdductMismatch { formula: String, column: String },
    #[error("invalid adduct: {0}")]
    Adduct(#[from] AdductError),
    #[error("calculated m/z {calculated} disagrees with assigned m/z {file}")]
    AssignedMzMismatch { file: f64, calculated: f64 },
    #[error("calculated ion DBE {calculated} disagrees with DBE column {file}")]
    DbeMismatch { file: f64, calculated: f64 },
    #[error("row fits {found:?} polarity, expected {expected:?}")]
    PolarityMismatch { expected: Polarity, found: Polarity },
}

#[cfg(test)]
mod tests {
    use ms_core::ion::Ion;

    use super::*;

    #[test]
    fn reads_inline_rows() {
        let csv = concat!(
            "Adduct,Peak #,Peak m/z,Class,Intensity,Assigned m/z,Formula,DBE\n",
            "H,1234,175.02,unknown,123456,175.023714,C6 H6 O6 [H],3.5\n",
            "H,1235,175.03,unknown,654321,175.023714,C6 H6 O6 [H],3.5\n",
        );
        let run = read(
            std::io::Cursor::new(csv),
            &ComposerReadOptions::new("inline", Polarity::Positive),
        )
        .unwrap();
        assert_eq!(run.peak_count(), 2);
        assert!(run.schema().has_assignments);
    }

    #[test]
    fn groups_nonconsecutive_peak_ids_and_preserves_candidate_order() {
        let csv = format!(
            "{HEADER}{}{}{}{}",
            csv_row(7, "C7 H8 O2", Polarity::Negative),
            csv_row(3, "C8 H10 O2", Polarity::Negative),
            csv_row(7, "C9 H12 O2", Polarity::Negative),
            csv_row(7, "C6 H6 O6 [H]", Polarity::Negative),
        );
        // Radical rows are buffered in Infer mode until the [H] row decides.
        for mode in [PolarityMode::Infer, PolarityMode::Known(Polarity::Negative)] {
            let run = read_csv(&csv, mode, 0.01).unwrap();
            assert_eq!(run.peak_count(), 2);
            assert_eq!(run.peak_ids().unwrap(), [7, 3]);
            let assignments = run.assignments().unwrap();
            assert_eq!(assignments.assignment_count(), 4);
            let expected = [
                build_assignment("C7 H8 O2", None, Polarity::Negative).unwrap(),
                build_assignment("C9 H12 O2", None, Polarity::Negative).unwrap(),
                build_assignment("C6 H6 O6", Some("H"), Polarity::Negative).unwrap(),
            ];
            assert_eq!(assignments.candidates(0).unwrap(), expected);
            assert_eq!(
                assignments.candidates(1).unwrap(),
                [build_assignment("C8 H10 O2", None, Polarity::Negative).unwrap()]
            );
        }
    }

    #[test]
    fn rejects_conflicting_measurements_for_duplicate_peak_ids() {
        let row = csv_row(7, "C6 H6 O6 [H]", Polarity::Positive);
        for (replacement, expected_column) in [(",2,1,", "Peak m/z"), (",1,2,", "Intensity")] {
            let conflicting = row.replacen(",1,1,", replacement, 1);
            let csv = format!("{HEADER}{row}{conflicting}");
            assert!(matches!(
                read_csv(&csv, PolarityMode::Infer, DEFAULT_MZ_CHECK_TOLERANCE_MZ),
                Err(ComposerReadError::Row {
                    line: 3,
                    source: ComposerRowError::ConflictingPeakData {
                        peak_id: 7,
                        column,
                        expected: 1.0,
                        found: 2.0,
                    },
                }) if column == expected_column
            ));
        }
    }

    #[test]
    fn validates_each_assignment_for_duplicate_peak_ids() {
        let row = csv_row(7, "C6 H6 O6 [H]", Polarity::Positive);
        let invalid = row.replace(",3.5\n", ",9.0\n");
        assert!(matches!(
            read_csv(
                &format!("{HEADER}{row}{invalid}"),
                PolarityMode::Infer,
                DEFAULT_MZ_CHECK_TOLERANCE_MZ,
            ),
            Err(ComposerReadError::Row {
                line: 3,
                source: ComposerRowError::DbeMismatch { .. },
            })
        ));
    }

    #[test]
    fn resolves_columns_from_header() {
        let columns = ComposerColumns::from_header(
            "Adduct, Peak #, Peak m/z, Class, Intensity, Assigned m/z, Formula, DBE",
        )
        .unwrap();
        assert_eq!(
            columns,
            ComposerColumns {
                peak_id: 1,
                mz: 2,
                intensity: 4,
                assigned_mz: 5,
                formula: 6,
                adduct: 0,
                dbe: 7,
                column_count: 8,
            }
        );
    }

    #[test]
    fn rejects_header_missing_required_column() {
        let err = ComposerColumns::from_header("Peak #,Peak m/z,Intensity,Assigned m/z,Formula")
            .unwrap_err();
        assert!(matches!(err, ComposerReadError::MissingColumn("Adduct")));
    }

    #[test]
    fn splits_adduct_suffix() {
        let formula = "C23 H34 [H]";
        let (body, adduct) = split_adduct_suffix(formula).unwrap();
        assert_eq!(body, "C23 H34");
        assert_eq!(adduct, Some("H"));
    }

    #[test]
    fn splits_adduct_suffix_without_suffix() {
        let formula = "C23 H34";
        let (body, adduct) = split_adduct_suffix(formula).unwrap();
        assert_eq!(body, "C23 H34");
        assert_eq!(adduct, None);
    }

    #[test]
    fn checks_adduct_mismatch() {
        let mut raw = RawComposerRow {
            peak_id: "1",
            mz: "1",
            intensity: "1",
            assigned_mz: "1",
            formula: "C6 H6 [H]",
            adduct: "H",
            dbe: "3.5",
        };
        assert!(check_adduct_mismatch(&raw, Some("H")).is_ok());
        assert!(matches!(
            check_adduct_mismatch(&raw, Some("Na")),
            Err(ComposerRowError::AdductMismatch { .. })
        ));
        assert!(matches!(
            check_adduct_mismatch(&raw, None),
            Err(ComposerRowError::AdductMismatch { .. })
        ));
        raw.adduct = "";
        assert!(check_adduct_mismatch(&raw, None).is_ok());
        assert!(matches!(
            ComposerRow::from_raw(&raw, Polarity::Positive, DEFAULT_MZ_CHECK_TOLERANCE_MZ),
            Err(ComposerRowError::AdductMismatch { .. })
        ));
    }

    fn assert_assignment_ion(
        neutral_formula: &str,
        adduct: Option<&str>,
        polarity: Polarity,
        expected_ion_formula: &str,
    ) {
        let charge = match polarity {
            Polarity::Positive => Charge::Positive(std::num::NonZeroU8::MIN),
            Polarity::Negative => Charge::Negative(std::num::NonZeroU8::MIN),
        };
        let assignment = build_assignment(neutral_formula, adduct, polarity).unwrap();

        let ion: &Ion = assignment.ion();

        let expected_ion_formula = Formula::parse(expected_ion_formula).unwrap();
        let expected_ion = Ion::new(expected_ion_formula, charge);
        assert_eq!(ion, &expected_ion);
    }

    #[test]
    fn build_assignment_from_formula_and_adduct() {
        assert_assignment_ion("C24 H42 O1", Some("H"), Polarity::Positive, "C24 H43 O1");
        assert_assignment_ion("C24 H42 O1", Some("H"), Polarity::Negative, "C24 H41 O1");
        assert_assignment_ion("C24 H42 O1", None, Polarity::Positive, "C24 H42 O1");
        assert_assignment_ion("C24 H42 O1", None, Polarity::Negative, "C24 H42 O1");
        assert_assignment_ion("C9 H18 O3", Some("Na"), Polarity::Positive, "C9 H18 Na1 O3");
        assert_assignment_ion("C9 H18 O3", Some("Cl"), Polarity::Negative, "C9 H18 Cl1 O3");
        assert_assignment_ion("C9 H18 O3", Some("Cl"), Polarity::Positive, "C9 H18 Cl1 O3");
    }

    #[test]
    fn composer_row_from_raw() {
        let raw_row = RawComposerRow {
            peak_id: "1234",
            mz: "175.02",
            intensity: "123456",
            assigned_mz: "175.023714",
            formula: "C6 H6 O6 [H]",
            adduct: "H",
            dbe: "3.5",
        };
        let composer_row =
            ComposerRow::from_raw(&raw_row, Polarity::Positive, DEFAULT_MZ_CHECK_TOLERANCE_MZ)
                .unwrap();
        assert_eq!(composer_row.peak_id, 1234);
        assert_eq!(composer_row.mz, 175.02);
        assert_eq!(composer_row.intensity, 123456.0);

        let assignment = composer_row.assignment;
        let ion: &Ion = assignment.ion();

        let expected_ion_formula = Formula::parse("C6H7O6").unwrap();
        let expected_ion = Ion::new(
            expected_ion_formula,
            Charge::Positive(std::num::NonZeroU8::MIN),
        );
        assert_eq!(ion, &expected_ion);
    }

    const HEADER: &str = "Peak #,Peak m/z,Intensity,Assigned m/z,Formula,Adduct,DBE\n";

    /// A Composer row whose Assigned m/z and DBE are calculated for `polarity`.
    fn csv_row(peak_id: u64, formula: &str, polarity: Polarity) -> String {
        let (neutral, adduct) = split_adduct_suffix(formula).unwrap();
        let assignment = build_assignment(neutral, adduct, polarity).unwrap();
        let ion = assignment.ion();
        format!(
            "{peak_id},1,1,{mz:.6},{formula},{adduct},{dbe:.1}\n",
            mz = ion.mass_to_charge(),
            adduct = adduct.unwrap_or(""),
            dbe = ion.formula().dbe(),
        )
    }

    fn read_csv(
        csv: &str,
        polarity: impl Into<PolarityMode>,
        tolerance: f64,
    ) -> Result<Run, ComposerReadError> {
        let mut options = ComposerReadOptions::new("inline", polarity);
        options.mz_check_tolerance_mz = tolerance;
        read(std::io::Cursor::new(csv), &options)
    }

    fn charges(run: &Run) -> Vec<Charge> {
        let assignments = run.assignments().unwrap();
        (0..assignments.len())
            .map(|row| *assignments.candidates(row).unwrap()[0].ion().charge())
            .collect()
    }

    /// A positive-mode file with protonated, isotope, and radical rows.
    fn positive_csv() -> String {
        [
            HEADER.to_string(),
            csv_row(1, "C21 H34 [H]", Polarity::Positive),
            csv_row(2, "C23 13C1 H38 [H]", Polarity::Positive),
            csv_row(3, "C7 H8 O2", Polarity::Positive),
        ]
        .concat()
    }

    #[test]
    fn infers_positive_polarity() {
        let run = read_csv(
            &positive_csv(),
            PolarityMode::Infer,
            DEFAULT_MZ_CHECK_TOLERANCE_MZ,
        )
        .unwrap();
        assert_eq!(run.peak_count(), 3);
        assert!(
            charges(&run)
                .iter()
                .all(|charge| matches!(charge, Charge::Positive(_)))
        );
    }

    #[test]
    fn rejects_known_polarity_that_does_not_fit_the_data() {
        let error = read_csv(
            &positive_csv(),
            Polarity::Negative,
            DEFAULT_MZ_CHECK_TOLERANCE_MZ,
        )
        .unwrap_err();
        assert!(matches!(
            error,
            ComposerReadError::Row {
                line: 2,
                source: ComposerRowError::PolarityMismatch {
                    expected: Polarity::Negative,
                    found: Polarity::Positive,
                },
            }
        ));
    }

    #[test]
    fn infers_negative_polarity_and_rejects_later_positive_rows() {
        let negative = [
            csv_row(1, "C6 H6 O6 [H]", Polarity::Negative),
            csv_row(2, "C7 H8 O2", Polarity::Negative),
        ]
        .concat();
        let run = read_csv(
            &format!("{HEADER}{negative}"),
            PolarityMode::Infer,
            DEFAULT_MZ_CHECK_TOLERANCE_MZ,
        )
        .unwrap();
        assert!(
            charges(&run)
                .iter()
                .all(|charge| matches!(charge, Charge::Negative(_)))
        );

        let mixed = format!(
            "{HEADER}{negative}{}",
            csv_row(3, "C6 H6 O6 [H]", Polarity::Positive)
        );
        assert!(matches!(
            read_csv(&mixed, PolarityMode::Infer, DEFAULT_MZ_CHECK_TOLERANCE_MZ),
            Err(ComposerReadError::Row {
                line: 4,
                source: ComposerRowError::PolarityMismatch {
                    expected: Polarity::Negative,
                    found: Polarity::Positive,
                },
            })
        ));
    }

    #[test]
    fn holds_ambiguous_rows_until_a_decisive_row() {
        // With a 0.01 m/z tolerance a radical fits both polarities (they differ
        // by two electron masses), but the `[H]` row's DBE still decides.
        let radical = csv_row(1, "C7 H8 O2", Polarity::Negative);
        let protonated = csv_row(2, "C6 H6 O6 [H]", Polarity::Negative);

        let run = read_csv(
            &format!("{HEADER}{radical}{protonated}"),
            PolarityMode::Infer,
            0.01,
        )
        .unwrap();
        assert_eq!(run.peak_ids().unwrap(), [1, 2]);
        assert!(
            charges(&run)
                .iter()
                .all(|charge| matches!(charge, Charge::Negative(_)))
        );

        assert!(matches!(
            read_csv(&format!("{HEADER}{radical}"), PolarityMode::Infer, 0.01),
            Err(ComposerReadError::AmbiguousPolarity)
        ));
    }

    #[test]
    fn rejects_dbe_column_that_fits_neither_polarity() {
        let row = csv_row(1, "C6 H6 O6 [H]", Polarity::Positive).replace(",3.5\n", ",9.0\n");
        assert!(matches!(
            read_csv(
                &format!("{HEADER}{row}"),
                Polarity::Positive,
                DEFAULT_MZ_CHECK_TOLERANCE_MZ
            ),
            Err(ComposerReadError::Row {
                source: ComposerRowError::DbeMismatch { .. },
                ..
            })
        ));
    }
}
