//! Reader for Composer assigned mass-list CSV exports.
//!
//! Each data row is parsed in two stages:
//!
//! 1. [`RawComposerRow`]: the text fields located by header name, unvalidated.
//! 2. [`ComposerRow`]: a measured peak plus a validated [`Assignment`], built by
//!    [`ComposerRow::from_raw`].
//!
//! Derived columns (Class, DBE, atom counts, ppm/mDa error) are ignored; they
//! are recalculated from the formula. Polarity is not recorded in the file, so
//! the caller supplies it.

use std::{
    default,
    io::{BufRead, BufReader, Read},
};

use ms_core::{
    assignment::{Adduct, AdductError, AdductTerm, AdductTermSign, Assignment},
    formula::Formula,
    ion::Charge,
    parser::FormulaParseError,
    run::{PeakAssignments, PeakColumns, Polarity, Run, RunError, SourceInfo},
};

const DEFAULT_MZ_CHECK_TOLERANCE_MZ: f64 = 1e-6;

#[derive(Clone, Debug, PartialEq)]
pub struct ComposerReadOptions {
    pub source_id: String,
    pub filename: String,
    pub polarity: Polarity,
    /// Maximum allowed difference between our calculated m/z and the file's
    /// "Assigned m/z", in m/z.
    pub mz_check_tolerance_mz: f64,
}

impl default::Default for ComposerReadOptions {
    fn default() -> Self {
        Self {
            source_id: String::new(),
            filename: String::new(),
            polarity: Polarity::Positive,
            mz_check_tolerance_mz: DEFAULT_MZ_CHECK_TOLERANCE_MZ,
        }
    }
}

impl ComposerReadOptions {
    /// Uses the filename as the source ID.
    pub fn new(filename: impl Into<String>, polarity: Polarity) -> Self {
        let filename = filename.into();
        Self {
            source_id: filename.clone(),
            filename,
            polarity,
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
    column_count: usize,
}

impl ComposerColumns {
    /// Finds required columns by (trimmed) header name: `Peak #`, `Peak m/z`,
    /// `Intensity`, `Assigned m/z`, `Formula`, `Adduct`. Returns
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
    /// Validates numbers, normalizes the formula, builds the ion and adduct, and
    /// cross-checks the calculated m/z against `raw.assigned_mz`.
    pub fn from_raw(
        raw: &RawComposerRow<'_>,
        options: &ComposerReadOptions,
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

        // parse the formula and adduct
        let (neutral, adduct) = split_adduct_suffix(raw.formula)?;

        // check if the adduct in the raw row matches the expected adduct
        check_adduct_mismatch(raw, adduct)?;

        let assignment: Assignment = build_assignment(neutral, adduct, options.polarity)?;

        //validate our assignment against the assigned m/z
        let calculated = assignment.ion().mass_to_charge();
        if (calculated - assigned_mz).abs() > options.mz_check_tolerance_mz {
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
/// The adduct is added in positive mode (`[M+H]+`) and removed in negative
/// mode (`[M-H]-`).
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
    let (charge, sign) = match polarity {
        Polarity::Positive => (Charge::Positive(one), AdductTermSign::Add),
        Polarity::Negative => (Charge::Negative(one), AdductTermSign::Remove),
    };

    let adduct = adduct_formula
        .map(|formula| Adduct::new(1, vec![AdductTerm::new(sign, 1, formula)?]))
        .transpose()?;
    Ok(Assignment::from_neutral(neutral_formula, adduct, charge)?)
}

/// Reads a Composer export into a flat [`Run`] with one assignment per peak.
///
/// Source `Peak #` values become peak IDs.
pub fn read<R: Read>(input: R, options: &ComposerReadOptions) -> Result<Run, ComposerReadError> {
    let mut lines = BufReader::new(input).lines();
    let header = lines.next().ok_or(ComposerReadError::MissingHeader)??;
    let columns = ComposerColumns::from_header(header.trim_start_matches('\u{feff}'))?;

    let mut peak_id = Vec::new();
    let mut peaks = PeakColumns::default();
    let mut assignments = PeakAssignments::new();
    for (index, line) in lines.enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let line_number = index + 2;
        let row = RawComposerRow::split(&line, &columns)
            .and_then(|raw| ComposerRow::from_raw(&raw, options))
            .map_err(|source| ComposerReadError::Row {
                line: line_number,
                source,
            })?;
        peak_id.push(row.peak_id);
        peaks.mz.push(row.mz);
        peaks.intensity.push(row.intensity);
        assignments.push_peak([row.assignment]);
    }

    let source = SourceInfo {
        source_id: options.source_id.clone(),
        filename: options.filename.clone(),
        reader_format: "composer".to_owned(),
        rt_unit: None,
    };
    Ok(Run::flat(source, peak_id, peaks)?.with_assignments(assignments)?)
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
    #[error(transparent)]
    Run(#[from] RunError),
}

#[derive(Debug, thiserror::Error)]
pub enum ComposerRowError {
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
}

#[cfg(test)]
mod tests {
    use ms_core::ion::Ion;

    use super::*;

    #[test]
    fn reads_inline_rows() {
        let csv = concat!(
            "Adduct,Peak #,Peak m/z,Class,Intensity,Assigned m/z,Formula\n",
            "H,1234,175.02,unknown,123456,175.023714,C6 H6 O6 [H]\n",
            "H,1235,175.03,unknown,654321,175.023714,C6 H6 O6 [H]\n",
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
    fn resolves_columns_from_header() {
        let columns = ComposerColumns::from_header(
            "Adduct, Peak #, Peak m/z, Class, Intensity, Assigned m/z, Formula",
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
                column_count: 7,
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
            ComposerRow::from_raw(&raw, &ComposerReadOptions::default()),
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
    }

    #[test]
    fn composer_row_from_raw() {
        let options = ComposerReadOptions::default();
        let raw_row = RawComposerRow {
            peak_id: "1234",
            mz: "175.02",
            intensity: "123456",
            assigned_mz: "175.023714",
            formula: "C6 H6 O6 [H]",
            adduct: "H",
        };
        let composer_row = ComposerRow::from_raw(&raw_row, &options).unwrap();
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
}
