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
//! every row against [`Formula::dbe`], which uses element valences. Some
//! exports count Na as trivalent; see [`ComposerRepair::TrivalentSodiumDbe`].
//! Some exports give labelled isotopes such as `17O` an approximate mass; see
//! [`ComposerRepair::CorrectIsotopeMasses`]. Some formulas disagree with the
//! Class column (Ba, P or V missing, spurious Na or Cl); see
//! [`ComposerRepair::ElementsFromClass`].
//!
//! Polarity is not recorded in the file. The caller either supplies it
//! ([`PolarityMode::Known`]) or lets the reader infer it ([`PolarityMode::Infer`]):
//! a `[H]` row's DBE differs from the neutral's by -0.5 for `[M+H]+` and +0.5
//! for `[M-H]-`, and a radical's assigned m/z differs by two electron masses.
//! Either way every row is checked against the polarity, and a row that only
//! fits the other polarity is reported as [`ComposerRowError::PolarityMismatch`].
//!
//! [`read`] and [`read_with_report`] take a [`ComposerReadPolicy`]; the default
//! is strict. Use [`read_with_report`] to track rejected rows.

use std::{
    collections::{BTreeMap, HashMap},
    io::{BufRead, BufReader, Read},
};

use ms_core::{
    assignment::{Adduct, AdductError, AdductTerm, AdductTermSign, Assignment},
    formula::{Formula, UnknownValenceError},
    ion::Charge,
    parser::FormulaParseError,
    run::{PeakAssignments, PeakColumns, Polarity, Run, RunError, SourceInfo},
};

// 1e-6 seems reasonable however have seen some rounding differences
const DEFAULT_MZ_CHECK_TOLERANCE_MZ: f64 = 2e-6;

/// m/z tolerance for [`ComposerRepair::CorrectIsotopeMasses`]. Covers the
/// observed approximations (17O +0.0009, 18O −0.0025, 2H +0.0029, 33S −0.0040).
pub const ISOTOPE_MZ_CHECK_TOLERANCE_MZ: f64 = 0.005;

/// m/z tolerance for [`ComposerRepair::ElementsFromClass`]. Composer's 138Ba
/// mass is about 6e-6 lower than ours.
pub const ELEMENTS_FROM_CLASS_MZ_CHECK_TOLERANCE_MZ: f64 = 1e-5;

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

/// Row error categories that can be counted or explicitly skipped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ComposerRowErrorKind {
    ColumnCount,
    InvalidNumber,
    InvalidFormula,
    AdductMismatch,
    InvalidAdduct,
    AssignedMzMismatch,
    DbeMismatch,
    UnknownValence,
    PolarityMismatch,
    ConflictingPeakData,
}

/// What to discard when a row error is skipped. Neither rewrites the formula
/// or bypasses a validation check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComposerSkipAction {
    /// Discard the CSV row: its measurements and its candidate. Other
    /// candidates for the same peak survive; a peak with none left is absent.
    DropRow,
    /// Keep the peak's measurements, discard only this candidate. A peak with
    /// no candidates left stays in the run, unassigned. Requires `Peak #`,
    /// `Peak m/z` and `Intensity` to parse; otherwise the error is unhandled.
    /// For [`ComposerRowErrorKind::ConflictingPeakData`] the peak is already
    /// present, so this is the same as [`DropRow`](Self::DropRow).
    DropAssignment,
}

/// Opt-in acceptance of known export conventions that fail a strict check.
/// Rows that need one are counted in [`ComposerReadReport::repaired`]. Only
/// [`ElementsFromClass`](Self::ElementsFromClass) changes the assignment.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ComposerRepair {
    /// Accept a DBE column that counts each Na as trivalent (+½) rather than
    /// monovalent (−½), i.e. exactly one higher per Na than the calculated
    /// ion DBE.
    TrivalentSodiumDbe,
    /// Accept an Assigned m/z within [`ISOTOPE_MZ_CHECK_TOLERANCE_MZ`] when the
    /// formula has a labelled isotope other than carbon (e.g. `17O`, `18O`,
    /// `2H`, `33S`). Some exports give these an approximate mass (the main
    /// isotope plus the 13C−12C spacing per extra neutron); the assignment
    /// keeps exact masses.
    CorrectIsotopeMasses,
    /// Reconcile the neutral formula's elements other than C and H with the
    /// Class column: add elements only Class has, with Class's count (e.g.
    /// Formula `C20 H24 O2 [Na]`, Class `BaO2`), and remove elements Class
    /// lacks (e.g. Formula `C7H16N2S2Na2 [Na]`, Class `N2S2`). Elements on both
    /// sides are kept as written. Changes the assignment. Accepted only if the
    /// Assigned m/z then fits within [`ELEMENTS_FROM_CLASS_MZ_CHECK_TOLERANCE_MZ`]
    /// and the DBE column fits either the new ion or the formula as written
    /// (Composer's DBE for an omitted P or V ignores it).
    ElementsFromClass,
}

/// How row errors are handled. The default is strict: no skips, no repairs,
/// and the read stops at the first row error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposerReadPolicy {
    /// Error categories to skip, and what to discard for each.
    pub skip: BTreeMap<ComposerRowErrorKind, ComposerSkipAction>,
    pub repairs: Vec<ComposerRepair>,
    /// Stop at the first row error that is neither skipped nor repaired. If
    /// false, such rows are dropped and reading continues so every problem is
    /// reported, but the read still fails with the first of them.
    pub stop_for_problems: bool,
}

impl Default for ComposerReadPolicy {
    fn default() -> Self {
        Self {
            skip: BTreeMap::new(),
            repairs: Vec::new(),
            stop_for_problems: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposerRowDiagnostic {
    /// Physical, one-based line number in the input.
    pub line: usize,
    pub kind: ComposerRowErrorKind,
    pub message: String,
    /// `None` if the policy did not handle the error.
    pub skipped: Option<ComposerSkipAction>,
}

/// Counts are CSV rows, not unique peaks or candidate formulas.
///
/// Only the first error per rejected row is reported, plus a measurement
/// conflict if the row's peak is kept after dropping its assignment. Buffered
/// rows count as read but are not accepted until polarity is resolved.
/// Diagnostics are in line order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ComposerReadReport {
    pub rows_read: usize,
    /// Rows whose assignment was added to the run.
    pub rows_accepted: usize,
    /// Accepted rows that needed each repair.
    pub repaired: BTreeMap<ComposerRepair, usize>,
    pub diagnostics: Vec<ComposerRowDiagnostic>,
}

impl ComposerReadReport {
    /// Row errors skipped by the policy, with either action.
    pub fn skipped_rows(&self) -> usize {
        self.diagnostics
            .iter()
            .filter(|row| row.skipped.is_some())
            .count()
    }

    /// Includes skipped and unhandled errors.
    pub fn error_counts(&self) -> BTreeMap<ComposerRowErrorKind, usize> {
        let mut counts = BTreeMap::new();
        for row in &self.diagnostics {
            *counts.entry(row.kind).or_default() += 1;
        }
        counts
    }
}

#[derive(Debug)]
pub struct ComposerReadResult {
    pub run: Run,
    pub report: ComposerReadReport,
}

/// A fatal read error together with all diagnostics collected before stopping.
#[derive(Debug, thiserror::Error)]
#[error("{error}")]
pub struct ComposerReadFailure {
    #[source]
    pub error: ComposerReadError,
    pub report: ComposerReadReport,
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
    class: Option<usize>,
    column_count: usize,
}

impl ComposerColumns {
    /// Finds required columns by (trimmed) header name: `Peak #`, `Peak m/z`,
    /// `Intensity`, `Assigned m/z`, `Formula`, `Adduct`, `DBE`. Returns
    /// [`ComposerReadError::MissingColumn`] for the first one not present.
    /// `Class` is optional.
    fn from_header(header: &str) -> Result<Self, ComposerReadError> {
        let names: Vec<&str> = header.split(',').map(str::trim).collect();

        let optional = |name: &str| names.iter().position(|&column| column == name);
        let required =
            |name: &'static str| optional(name).ok_or(ComposerReadError::MissingColumn(name));

        Ok(Self {
            peak_id: required("Peak #")?,
            mz: required("Peak m/z")?,
            intensity: required("Intensity")?,
            assigned_mz: required("Assigned m/z")?,
            formula: required("Formula")?,
            adduct: required("Adduct")?,
            dbe: required("DBE")?,
            class: optional("Class"),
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
    /// Heteroatom class, e.g. `BaO2`; empty if the column is absent.
    pub class: &'a str,
}

impl<'a> RawComposerRow<'a> {
    /// Parses the peak's `Peak #`, `Peak m/z` and `Intensity`.
    fn peak(&self) -> Result<(u64, f64, f64), ComposerRowError> {
        let peak_id = self
            .peak_id
            .parse::<u64>()
            .map_err(|_| ComposerRowError::InvalidNumber {
                column: "Peak #",
                value: self.peak_id.to_string(),
            })?;
        let mz = self
            .mz
            .parse::<f64>()
            .map_err(|_| ComposerRowError::InvalidNumber {
                column: "Peak m/z",
                value: self.mz.to_string(),
            })?;
        let intensity =
            self.intensity
                .parse::<f64>()
                .map_err(|_| ComposerRowError::InvalidNumber {
                    column: "Intensity",
                    value: self.intensity.to_string(),
                })?;
        Ok((peak_id, mz, intensity))
    }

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
            class: columns.class.map_or("", |index| fields[index]),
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
    /// Repairs the row needed to pass its checks.
    pub repairs: Vec<ComposerRepair>,
}

impl ComposerRow {
    /// Validates numbers, normalizes the formula, builds the ion and adduct for
    /// `polarity`, and cross-checks the ion against `raw.assigned_mz` and
    /// `raw.dbe`. Strict: use [`Self::from_raw_with_repairs`] to accept known
    /// export conventions.
    pub fn from_raw(
        raw: &RawComposerRow<'_>,
        polarity: Polarity,
        mz_check_tolerance_mz: f64,
    ) -> Result<Self, ComposerRowError> {
        Self::from_raw_with_repairs(raw, polarity, mz_check_tolerance_mz, &[])
    }

    /// [`Self::from_raw`], but a failed cross-check is passed to the fix for
    /// its error; the row is accepted if an opted-in repair explains it.
    pub fn from_raw_with_repairs(
        raw: &RawComposerRow<'_>,
        polarity: Polarity,
        mz_check_tolerance_mz: f64,
        repairs: &[ComposerRepair],
    ) -> Result<Self, ComposerRowError> {
        let mut parsed = ParsedRow::parse(raw, polarity)?;
        // Check m/z before DBE: m/z rejects the wrong polarity, so a polarity
        // inference failure reports the DBE of the correct polarity. A repair
        // may change the assignment, so DBE is checked after it.
        if let Err(error) = parsed.check_mz(mz_check_tolerance_mz) {
            parsed.repair(error, repairs)?;
        }
        if let Err(error) = parsed.check_dbe() {
            parsed.repair(error, repairs)?;
        }
        Ok(parsed.row)
    }
}

/// A parsed row and the file columns it is cross-checked against.
struct ParsedRow<'a> {
    row: ComposerRow,
    assigned_mz: f64,
    file_dbe: f64,
    neutral: &'a str,
    adduct: Option<&'a str>,
    polarity: Polarity,
    class: &'a str,
    /// The ion as written, kept when [`ComposerRepair::ElementsFromClass`]
    /// replaces the assignment.
    written_ion: Option<Formula>,
}

impl<'a> ParsedRow<'a> {
    fn parse(raw: &RawComposerRow<'a>, polarity: Polarity) -> Result<Self, ComposerRowError> {
        let (peak_id, mz, intensity) = raw.peak()?;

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

        Ok(Self {
            row: ComposerRow {
                peak_id,
                mz,
                intensity,
                assignment,
                repairs: Vec::new(),
            },
            assigned_mz,
            file_dbe,
            neutral,
            adduct,
            polarity,
            class: raw.class,
            written_ion: None,
        })
    }

    fn ion_formula(&self) -> &Formula {
        self.row.assignment.ion().formula()
    }

    fn check_mz(&self, tolerance: f64) -> Result<(), ComposerRowError> {
        let calculated = self.row.assignment.ion().mass_to_charge();
        if (calculated - self.assigned_mz).abs() > tolerance {
            return Err(ComposerRowError::AssignedMzMismatch {
                file: self.assigned_mz,
                calculated,
            });
        }
        Ok(())
    }

    fn check_dbe(&self) -> Result<(), ComposerRowError> {
        let calculated = self.ion_formula().dbe()?;
        // Ion DBEs are multiples of 0.5, which f64 represents exactly.
        if calculated != self.file_dbe {
            return Err(ComposerRowError::DbeMismatch {
                file: self.file_dbe,
                calculated,
            });
        }
        Ok(())
    }

    /// Accepts a failed check if an opted-in repair for its error explains
    /// it, recording the repair; otherwise returns the error.
    fn repair(
        &mut self,
        error: ComposerRowError,
        repairs: &[ComposerRepair],
    ) -> Result<(), ComposerRowError> {
        let opted = |repair| repairs.contains(&repair);
        let repair = match error {
            ComposerRowError::AssignedMzMismatch { file, calculated } => {
                if opted(ComposerRepair::ElementsFromClass) && self.fix_elements_from_class() {
                    Some(ComposerRepair::ElementsFromClass)
                } else if opted(ComposerRepair::CorrectIsotopeMasses)
                    && self.fix_isotope_masses(file, calculated)
                {
                    Some(ComposerRepair::CorrectIsotopeMasses)
                } else {
                    None
                }
            }
            ComposerRowError::DbeMismatch { file, calculated } => {
                if opted(ComposerRepair::TrivalentSodiumDbe)
                    && self.fix_trivalent_sodium_dbe(file, calculated)
                {
                    Some(ComposerRepair::TrivalentSodiumDbe)
                } else {
                    self.dbe_fits_written_formula()
                        .then_some(ComposerRepair::ElementsFromClass)
                }
            }
            ComposerRowError::UnknownValence(_) => self
                .dbe_fits_written_formula()
                .then_some(ComposerRepair::ElementsFromClass),
            _ => None,
        };
        match repair {
            Some(repair) => {
                if !self.row.repairs.contains(&repair) {
                    self.row.repairs.push(repair);
                }
                Ok(())
            }
            None => Err(error),
        }
    }

    /// Whether the DBE column fits the formula as written, before
    /// [`ComposerRepair::ElementsFromClass`] changed it.
    fn dbe_fits_written_formula(&self) -> bool {
        self.written_ion
            .as_ref()
            .and_then(|ion| ion.dbe().ok())
            .is_some_and(|dbe| dbe == self.file_dbe)
    }

    /// See [`ComposerRepair::ElementsFromClass`]. Replaces the assignment if
    /// the reconciled ion fits the Assigned m/z.
    fn fix_elements_from_class(&mut self) -> bool {
        let (Ok(class), Ok(neutral)) = (Formula::parse(self.class), Formula::parse(self.neutral))
        else {
            return false;
        };
        let is_heteroatom = |symbol: &str| symbol != "C" && symbol != "H";
        let mut tokens = Vec::new();
        let mut changed = false;
        for count in neutral.atom_counts() {
            let symbol = count.atom.symbol();
            if is_heteroatom(symbol) && count_element(&class, symbol) == 0 {
                changed = true;
            } else {
                tokens.push(count.to_string());
            }
        }
        for count in class.atom_counts() {
            let symbol = count.atom.symbol();
            if is_heteroatom(symbol) && count_element(&neutral, symbol) == 0 {
                tokens.push(count.to_string());
                changed = true;
            }
        }
        if !changed {
            return false;
        }
        let Ok(assignment) = build_assignment(&tokens.join(" "), self.adduct, self.polarity) else {
            return false;
        };
        let calculated = assignment.ion().mass_to_charge();
        if (calculated - self.assigned_mz).abs() > ELEMENTS_FROM_CLASS_MZ_CHECK_TOLERANCE_MZ {
            return false;
        }
        self.written_ion = Some(self.ion_formula().clone());
        self.row.assignment = assignment;
        true
    }

    /// See [`ComposerRepair::CorrectIsotopeMasses`].
    fn fix_isotope_masses(&self, file: f64, calculated: f64) -> bool {
        let has_non_carbon_isotope = self
            .ion_formula()
            .atom_counts()
            .iter()
            .any(|count| count.atom.isotope_was_specified() && count.atom.symbol() != "C");
        has_non_carbon_isotope && (calculated - file).abs() <= ISOTOPE_MZ_CHECK_TOLERANCE_MZ
    }

    /// See [`ComposerRepair::TrivalentSodiumDbe`].
    fn fix_trivalent_sodium_dbe(&self, file: f64, calculated: f64) -> bool {
        let sodium = count_element(self.ion_formula(), "Na");
        sodium != 0 && file == calculated + f64::from(sodium)
    }
}

/// Total atoms of `symbol`, including labelled isotopes.
fn count_element(formula: &Formula, symbol: &str) -> i32 {
    formula
        .atom_counts()
        .iter()
        .filter(|count| count.atom.symbol() == symbol)
        .map(|count| count.count)
        .sum()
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
///
/// Shorthand for [`read_with_report`] that discards the report.
pub fn read<R: Read>(
    input: R,
    options: &ComposerReadOptions,
    policy: &ComposerReadPolicy,
) -> Result<Run, ComposerReadError> {
    read_with_report(input, options, policy)
        .map(|result| result.run)
        .map_err(|failure| failure.error)
}

/// Reads with a report of every row error, on both success and failure.
///
/// Header, I/O, unresolved polarity, and run-level validation errors are
/// always fatal. Rows failing formula or polarity validation do not decide
/// inferred polarity; duplicate measurement checks happen after polarity
/// resolution. If every row is dropped, a valid header yields an empty run.
///
/// ```
/// use std::collections::BTreeMap;
///
/// use ms_readers::readers::composer::{
///     read_with_report, ComposerReadOptions, ComposerReadPolicy, ComposerRowErrorKind,
///     ComposerSkipAction,
/// };
///
/// let policy = ComposerReadPolicy {
///     skip: BTreeMap::from([(
///         ComposerRowErrorKind::InvalidFormula,
///         ComposerSkipAction::DropAssignment,
///     )]),
///     ..ComposerReadPolicy::default()
/// };
/// let csv = "Peak #,Peak m/z,Intensity,Assigned m/z,Formula,Adduct,DBE\n";
/// let result = read_with_report(csv.as_bytes(), &ComposerReadOptions::default(), &policy)?;
/// assert_eq!(result.report.skipped_rows(), 0);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn read_with_report<R: Read>(
    input: R,
    options: &ComposerReadOptions,
    policy: &ComposerReadPolicy,
) -> Result<ComposerReadResult, Box<ComposerReadFailure>> {
    let mut report = ComposerReadReport::default();
    let result = read_reported(input, options, policy, &mut report);
    report.diagnostics.sort_by_key(|row| row.line);
    match result {
        Ok(run) => Ok(ComposerReadResult { run, report }),
        Err(error) => Err(Box::new(ComposerReadFailure { error, report })),
    }
}

fn read_reported<R: Read>(
    input: R,
    options: &ComposerReadOptions,
    policy: &ComposerReadPolicy,
    report: &mut ComposerReadReport,
) -> Result<Run, ComposerReadError> {
    let mut lines = BufReader::new(input).lines();
    let header = lines.next().ok_or(ComposerReadError::MissingHeader)??;
    let columns = ComposerColumns::from_header(header.trim_start_matches('\u{feff}'))?;
    let tolerance = options.mz_check_tolerance_mz;
    let repairs = policy.repairs.as_slice();

    let mut polarity = match options.polarity {
        PolarityMode::Known(polarity) => Some(polarity),
        PolarityMode::Infer => None,
    };
    // Rows held until a decisive row is found: rows that fit both polarities,
    // and rows that fit neither after the first held row, so peaks kept by
    // DropAssignment stay in file order.
    let mut pending: Vec<(usize, String, Option<ComposerRowError>)> = Vec::new();
    // Held rows were split successfully before buffering.
    fn split<'a>(text: &'a str, columns: &ComposerColumns) -> RawComposerRow<'a> {
        RawComposerRow::split(text, columns).expect("split before buffering")
    }

    let mut rows = RowSink {
        policy,
        report,
        table: PeakTable::default(),
        first_unhandled: None,
    };
    for (index, line) in lines.enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        rows.report.rows_read += 1;
        let line_number = index + 2;
        let raw = match RawComposerRow::split(&line, &columns) {
            Ok(raw) => raw,
            Err(error) => {
                rows.reject(line_number, None, error)?;
                continue;
            }
        };

        if let Some(polarity) = polarity {
            let row = row_with_polarity(&raw, polarity, tolerance, repairs);
            rows.accept(line_number, &raw, row)?;
            continue;
        }
        match infer_row_polarity(&raw, tolerance, repairs) {
            Ok(Some((inferred, row))) => {
                polarity = Some(inferred);
                for (pending_line, text, _) in pending.drain(..) {
                    let raw = split(&text, &columns);
                    let row = row_with_polarity(&raw, inferred, tolerance, repairs);
                    rows.accept(pending_line, &raw, row)?;
                }
                rows.accept(line_number, &raw, Ok(row))?;
            }
            Ok(None) => pending.push((line_number, line, None)),
            Err(error) if pending.is_empty() => rows.reject(line_number, Some(&raw), error)?,
            Err(error) => pending.push((line_number, line, Some(error))),
        }
    }
    if !pending.is_empty() {
        // Report held errors; the file fails on ambiguity regardless.
        for (line, text, error) in pending {
            if let Some(error) = error
                && rows
                    .reject(line, Some(&split(&text, &columns)), error)
                    .is_err()
            {
                break;
            }
        }
        return Err(ComposerReadError::AmbiguousPolarity);
    }
    if let Some(error) = rows.first_unhandled {
        return Err(error);
    }

    let source = SourceInfo {
        source_id: options.source_id.clone(),
        filename: options.filename.clone(),
        reader_format: "composer".to_owned(),
        rt_unit: None,
    };
    rows.table.into_run(source)
}

/// Peaks and their candidates, grouped by source `Peak #`.
#[derive(Default)]
struct PeakTable {
    peak_id: Vec<u64>,
    peaks: PeakColumns,
    rows: HashMap<u64, usize>,
    candidates: Vec<Vec<Assignment>>,
}

impl PeakTable {
    /// Returns the peak's row, adding it if new. A repeated `Peak #` must have
    /// exactly the same measurements.
    fn peak(&mut self, id: u64, mz: f64, intensity: f64) -> Result<usize, ComposerRowError> {
        if let Some(&index) = self.rows.get(&id) {
            for (column, expected, found) in [
                ("Peak m/z", self.peaks.mz[index], mz),
                ("Intensity", self.peaks.intensity[index], intensity),
            ] {
                if expected != found {
                    return Err(ComposerRowError::ConflictingPeakData {
                        peak_id: id,
                        column,
                        expected,
                        found,
                    });
                }
            }
            return Ok(index);
        }
        let index = self.peak_id.len();
        self.rows.insert(id, index);
        self.peak_id.push(id);
        self.peaks.mz.push(mz);
        self.peaks.intensity.push(intensity);
        self.candidates.push(Vec::new());
        Ok(index)
    }

    fn push(&mut self, row: ComposerRow) -> Result<(), ComposerRowError> {
        let index = self.peak(row.peak_id, row.mz, row.intensity)?;
        self.candidates[index].push(row.assignment);
        Ok(())
    }

    fn into_run(self, source: SourceInfo) -> Result<Run, ComposerReadError> {
        let mut assignments = PeakAssignments::new();
        for peak_candidates in self.candidates {
            assignments.push_peak(peak_candidates);
        }
        Ok(Run::flat(source, self.peak_id, self.peaks)?.with_assignments(assignments)?)
    }
}

/// Adds rows to the table, applying the policy to row errors.
struct RowSink<'a> {
    policy: &'a ComposerReadPolicy,
    report: &'a mut ComposerReadReport,
    table: PeakTable,
    first_unhandled: Option<ComposerReadError>,
}

impl RowSink<'_> {
    fn accept(
        &mut self,
        line: usize,
        raw: &RawComposerRow<'_>,
        row: Result<ComposerRow, ComposerRowError>,
    ) -> Result<(), ComposerReadError> {
        match row.and_then(|row| {
            let repairs = row.repairs.clone();
            self.table.push(row).map(|()| repairs)
        }) {
            Ok(repairs) => {
                self.report.rows_accepted += 1;
                for repair in repairs {
                    *self.report.repaired.entry(repair).or_default() += 1;
                }
                Ok(())
            }
            Err(error) => self.reject(line, Some(raw), error),
        }
    }

    /// Records the error and applies its skip action. Unhandled errors stop
    /// the read, or are kept for the end if `stop_for_problems` is false.
    fn reject(
        &mut self,
        line: usize,
        raw: Option<&RawComposerRow<'_>>,
        error: ComposerRowError,
    ) -> Result<(), ComposerReadError> {
        let kind = error.kind();
        let mut skipped = self.policy.skip.get(&kind).copied();
        let mut keep_peak = None;
        if skipped == Some(ComposerSkipAction::DropAssignment)
            && kind != ComposerRowErrorKind::ConflictingPeakData
        {
            match raw.map(RawComposerRow::peak) {
                Some(Ok(peak)) => keep_peak = Some(peak),
                _ => skipped = None,
            }
        }
        self.report.diagnostics.push(ComposerRowDiagnostic {
            line,
            kind,
            message: error.to_string(),
            skipped,
        });

        if skipped.is_none() {
            let error = ComposerReadError::Row {
                line,
                source: error,
            };
            if self.policy.stop_for_problems {
                return Err(error);
            }
            self.first_unhandled.get_or_insert(error);
        } else if let Some((id, mz, intensity)) = keep_peak
            && let Err(conflict) = self.table.peak(id, mz, intensity)
        {
            return self.reject(line, None, conflict);
        }
        Ok(())
    }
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
    repairs: &[ComposerRepair],
) -> Result<ComposerRow, ComposerRowError> {
    ComposerRow::from_raw_with_repairs(raw, polarity, tolerance, repairs).map_err(|error| {
        let found = opposite(polarity);
        match ComposerRow::from_raw_with_repairs(raw, found, tolerance, repairs) {
            Ok(_) => ComposerRowError::PolarityMismatch {
                expected: polarity,
                found,
            },
            Err(_) => error,
        }
    })
}

/// Returns the polarity and row when exactly one polarity fits, `None` when
/// both fit, and an error when neither does. That error comes from the
/// polarity whose m/z fits, if any, so a DBE mismatch is not hidden behind the
/// wrong polarity's m/z.
fn infer_row_polarity(
    raw: &RawComposerRow<'_>,
    tolerance: f64,
    repairs: &[ComposerRepair],
) -> Result<Option<(Polarity, ComposerRow)>, ComposerRowError> {
    match (
        ComposerRow::from_raw_with_repairs(raw, Polarity::Positive, tolerance, repairs),
        ComposerRow::from_raw_with_repairs(raw, Polarity::Negative, tolerance, repairs),
    ) {
        (Ok(row), Err(_)) => Ok(Some((Polarity::Positive, row))),
        (Err(_), Ok(row)) => Ok(Some((Polarity::Negative, row))),
        (Ok(_), Ok(_)) => Ok(None),
        (Err(ComposerRowError::AssignedMzMismatch { .. }), Err(negative)) => Err(negative),
        (Err(positive), Err(_)) => Err(positive),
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
    #[error("cannot calculate ion DBE: {0}")]
    UnknownValence(#[from] UnknownValenceError),
    #[error("row fits {found:?} polarity, expected {expected:?}")]
    PolarityMismatch { expected: Polarity, found: Polarity },
}

impl ComposerRowError {
    pub fn kind(&self) -> ComposerRowErrorKind {
        match self {
            Self::ColumnCount { .. } => ComposerRowErrorKind::ColumnCount,
            Self::InvalidNumber { .. } => ComposerRowErrorKind::InvalidNumber,
            Self::Formula(_) => ComposerRowErrorKind::InvalidFormula,
            Self::AdductMismatch { .. } => ComposerRowErrorKind::AdductMismatch,
            Self::Adduct(_) => ComposerRowErrorKind::InvalidAdduct,
            Self::AssignedMzMismatch { .. } => ComposerRowErrorKind::AssignedMzMismatch,
            Self::DbeMismatch { .. } => ComposerRowErrorKind::DbeMismatch,
            Self::UnknownValence(_) => ComposerRowErrorKind::UnknownValence,
            Self::PolarityMismatch { .. } => ComposerRowErrorKind::PolarityMismatch,
            Self::ConflictingPeakData { .. } => ComposerRowErrorKind::ConflictingPeakData,
        }
    }
}

#[cfg(test)]
mod tests {
    use ms_core::ion::Ion;

    use super::*;
    use ComposerSkipAction::{DropAssignment, DropRow};

    fn invalid_formula_row(peak_id: u64) -> String {
        csv_row(peak_id, "C6 H6 O6 [H]", Polarity::Positive).replace("C6 H6 O6 [H]", "? [H]")
    }

    fn skipping(
        skip: impl IntoIterator<Item = (ComposerRowErrorKind, ComposerSkipAction)>,
    ) -> ComposerReadPolicy {
        ComposerReadPolicy {
            skip: skip.into_iter().collect(),
            ..ComposerReadPolicy::default()
        }
    }

    /// Renders a read for snapshots: the error or peaks (`id×candidates`) and
    /// polarity, the row counts, then each diagnostic and how it was handled.
    fn summary(result: &Result<ComposerReadResult, Box<ComposerReadFailure>>) -> String {
        let mut lines = Vec::new();
        let report = match result {
            Ok(ComposerReadResult { run, report }) => {
                let assignments = run.assignments().unwrap();
                let peaks: Vec<_> = run
                    .peak_ids()
                    .unwrap()
                    .iter()
                    .enumerate()
                    .map(|(row, id)| format!("{id}×{}", assignments.candidates(row).unwrap().len()))
                    .collect();
                lines.push(match peaks.is_empty() {
                    true => "peaks: none".to_string(),
                    false => format!("peaks: {}", peaks.join(" ")),
                });
                let mut polarities: Vec<_> = (0..assignments.len())
                    .flat_map(|row| assignments.candidates(row).unwrap())
                    .map(|assignment| match assignment.ion().charge() {
                        Charge::Positive(_) => "Positive",
                        Charge::Negative(_) => "Negative",
                        Charge::Neutral => "Neutral",
                    })
                    .collect();
                polarities.dedup();
                if !polarities.is_empty() {
                    lines.push(format!("polarity: {}", polarities.join(", ")));
                }
                report
            }
            Err(failure) => {
                lines.push(match &failure.error {
                    ComposerReadError::Row { line, source } => {
                        format!("error: line {line}: {:?}", source.kind())
                    }
                    error => format!("error: {error:?}"),
                });
                &failure.report
            }
        };
        lines.push(format!(
            "rows: read {}, accepted {}",
            report.rows_read, report.rows_accepted
        ));
        for (repair, count) in &report.repaired {
            lines.push(format!("repaired: {repair:?}×{count}"));
        }
        for row in &report.diagnostics {
            let handling = row
                .skipped
                .map_or("unhandled".to_string(), |action| format!("{action:?}"));
            lines.push(format!("line {}: {:?}, {handling}", row.line, row.kind));
        }
        lines.join("\n")
    }

    fn read_policy(
        csv: &str,
        options: &ComposerReadOptions,
        policy: &ComposerReadPolicy,
    ) -> String {
        summary(&read_with_report(csv.as_bytes(), options, policy))
    }

    #[test]
    fn trivalent_sodium_dbe_is_an_opt_in_repair() {
        let sodium = csv_row(7, "C3 H5 O4 Na1 [H]", Polarity::Negative);
        let other = csv_row(8, "C6 H6 O6 [H]", Polarity::Negative);
        let csv = format!("{HEADER}{}{other}", sodium.replace(",1.5\n", ",2.5\n"));
        let options = ComposerReadOptions::default();
        insta::assert_snapshot!(read_policy(&csv, &options, &ComposerReadPolicy::default()), @r"
        error: line 2: DbeMismatch
        rows: read 1, accepted 0
        line 2: DbeMismatch, unhandled
        ");

        let policy = ComposerReadPolicy {
            repairs: vec![ComposerRepair::TrivalentSodiumDbe],
            ..ComposerReadPolicy::default()
        };
        insta::assert_snapshot!(read_policy(&csv, &options, &policy), @r"
        peaks: 7×1 8×1
        polarity: Negative
        rows: read 2, accepted 2
        repaired: TrivalentSodiumDbe×1
        ");

        // Only an offset of exactly one per Na is accepted.
        let csv = format!("{HEADER}{}{other}", sodium.replace(",1.5\n", ",3.5\n"));
        insta::assert_snapshot!(read_policy(&csv, &options, &policy), @r"
        error: line 2: DbeMismatch
        rows: read 1, accepted 0
        line 2: DbeMismatch, unhandled
        ");
    }

    #[test]
    fn isotope_mz_tolerance_is_an_opt_in_repair() {
        let with_mz_offset = |peak_id, formula, offset: f64| {
            let row = csv_row(peak_id, formula, Polarity::Negative);
            let mut fields: Vec<_> = row.trim_end().split(',').map(str::to_owned).collect();
            let assigned_mz = fields[3].parse::<f64>().unwrap();
            fields[3] = format!("{:.6}", assigned_mz + offset);
            format!("{}\n", fields.join(","))
        };
        // Synthetic rows use a small approximate-mass offset for 17O.
        let oxygen_17 = with_mz_offset(7, "C2 H4 O 17O [H]", -0.001);
        let mixed = with_mz_offset(8, "C2 H4 O 17O S 34S [H]", -0.001);
        let csv = format!("{HEADER}{oxygen_17}{mixed}");
        let options = ComposerReadOptions::new("inline", Polarity::Negative);
        insta::assert_snapshot!(read_policy(&csv, &options, &ComposerReadPolicy::default()), @"
        error: line 2: AssignedMzMismatch
        rows: read 1, accepted 0
        line 2: AssignedMzMismatch, unhandled
        ");

        let policy = ComposerReadPolicy {
            repairs: vec![ComposerRepair::CorrectIsotopeMasses],
            ..ComposerReadPolicy::default()
        };
        insta::assert_snapshot!(read_policy(&csv, &options, &policy), @"
        peaks: 7×1 8×1
        polarity: Negative
        rows: read 2, accepted 2
        repaired: CorrectIsotopeMasses×2
        ");

        // The looser tolerance needs a non-carbon isotope and still has a limit.
        let plain = with_mz_offset(9, "C2 H4 O2 [H]", -0.001);
        let csv = format!("{HEADER}{plain}");
        insta::assert_snapshot!(read_policy(&csv, &options, &policy), @"
        error: line 2: AssignedMzMismatch
        rows: read 1, accepted 0
        line 2: AssignedMzMismatch, unhandled
        ");
        let csv = format!("{HEADER}{}", with_mz_offset(7, "C2 H4 O 17O [H]", -0.006));
        insta::assert_snapshot!(read_policy(&csv, &options, &policy), @"
        error: line 2: AssignedMzMismatch
        rows: read 1, accepted 0
        line 2: AssignedMzMismatch, unhandled
        ");
    }

    #[test]
    fn elements_from_class_is_an_opt_in_repair() {
        let ba_assigned_mz = build_assignment("C2 H4 O Ba", Some("Na"), Polarity::Positive)
            .unwrap()
            .ion()
            .mass_to_charge()
            .to_string();
        let raw = RawComposerRow {
            peak_id: "1",
            mz: &ba_assigned_mz,
            intensity: "1000",
            assigned_mz: &ba_assigned_mz,
            formula: "C2 H4 O [Na]",
            adduct: "Na",
            dbe: "0.5",
            class: "BaO",
        };
        let tolerance = DEFAULT_MZ_CHECK_TOLERANCE_MZ;
        let repairs = [ComposerRepair::ElementsFromClass];
        assert!(matches!(
            ComposerRow::from_raw(&raw, Polarity::Positive, tolerance),
            Err(ComposerRowError::AssignedMzMismatch { .. })
        ));

        let row = ComposerRow::from_raw_with_repairs(&raw, Polarity::Positive, tolerance, &repairs)
            .unwrap();
        assert_eq!(row.repairs, repairs);
        assert_eq!(
            row.assignment.ion().formula(),
            &Formula::parse("C2 H4 Ba1 Na1 O1").unwrap()
        );

        // Elements Class lacks are removed: Na2 is spurious, Na is the adduct
        // ([M+Na]-).
        let sodium_assigned_mz = build_assignment("C2 H4 O", Some("Na"), Polarity::Negative)
            .unwrap()
            .ion()
            .mass_to_charge()
            .to_string();
        let spurious_sodium = RawComposerRow {
            peak_id: "2",
            mz: &sodium_assigned_mz,
            intensity: "2000",
            assigned_mz: &sodium_assigned_mz,
            formula: "C2 H4 O Na2 [Na]",
            adduct: "Na",
            dbe: "0.5",
            class: "O",
        };
        let row = ComposerRow::from_raw_with_repairs(
            &spurious_sodium,
            Polarity::Negative,
            tolerance,
            &repairs,
        )
        .unwrap();
        assert_eq!(
            row.assignment.ion().formula(),
            &Formula::parse("C2 H4 Na1 O1").unwrap()
        );

        // The DBE column may describe the formula as written: V has no
        // valence, so only the V-free formula gives Composer's DBE.
        let vanadium_assigned_mz = build_assignment("C2 H4 O V", Some("H"), Polarity::Positive)
            .unwrap()
            .ion()
            .mass_to_charge()
            .to_string();
        let vanadium = RawComposerRow {
            peak_id: "3",
            mz: &vanadium_assigned_mz,
            intensity: "3000",
            assigned_mz: &vanadium_assigned_mz,
            formula: "C2 H4 O [H]",
            adduct: "H",
            dbe: "0.5",
            class: "OV",
        };
        let row =
            ComposerRow::from_raw_with_repairs(&vanadium, Polarity::Positive, tolerance, &repairs)
                .unwrap();
        assert_eq!(row.repairs, repairs);
        assert_eq!(
            row.assignment.ion().formula(),
            &Formula::parse("C2 H5 O1 V1").unwrap()
        );

        // The reconciled ion must fit the Assigned m/z.
        let wrong_ba_mz = format!("{:.8}", ba_assigned_mz.parse::<f64>().unwrap() + 0.00002);
        for raw in [
            RawComposerRow { class: "O2", ..raw },
            RawComposerRow { class: "", ..raw },
            RawComposerRow {
                assigned_mz: &wrong_ba_mz,
                ..raw
            },
        ] {
            assert!(matches!(
                ComposerRow::from_raw_with_repairs(&raw, Polarity::Positive, tolerance, &repairs),
                Err(ComposerRowError::AssignedMzMismatch { .. })
            ));
        }

        // The reader takes Class from the header when present.
        let csv = format!(
            "Peak #,Peak m/z,Intensity,Assigned m/z,Formula,Adduct,DBE,Class\n\
            1,{ba_assigned_mz},1000,{ba_assigned_mz},C2 H4 O [Na],Na,0.5,BaO\n"
        );
        let options = ComposerReadOptions::new("inline", Polarity::Positive);
        let policy = ComposerReadPolicy {
            repairs: repairs.to_vec(),
            ..ComposerReadPolicy::default()
        };
        insta::assert_snapshot!(read_policy(&csv, &options, &policy), @"
        peaks: 1×1
        polarity: Positive
        rows: read 1, accepted 1
        repaired: ElementsFromClass×1
        ");
    }

    #[test]
    fn elements_without_a_valence_are_reported() {
        let csv = format!(
            "{HEADER}{}",
            csv_row(7, "C34 H32 N4 Ni1 [H]", Polarity::Negative)
        );
        let options = ComposerReadOptions::default();
        insta::assert_snapshot!(read_policy(&csv, &options, &ComposerReadPolicy::default()), @r"
        error: line 2: UnknownValence
        rows: read 1, accepted 0
        line 2: UnknownValence, unhandled
        ");
    }

    #[test]
    fn strict_reporting_stops_at_the_first_row_error() {
        let csv = format!(
            "{HEADER}{}{}",
            invalid_formula_row(7),
            csv_row(8, "C6 H6 O6 [H]", Polarity::Positive),
        );
        let options = ComposerReadOptions::default();
        insta::assert_snapshot!(read_policy(&csv, &options, &ComposerReadPolicy::default()), @r"
        error: line 2: InvalidFormula
        rows: read 1, accepted 0
        line 2: InvalidFormula, unhandled
        ");
    }

    #[test]
    fn skipping_invalid_formulas_preserves_valid_candidates_for_the_same_peak() {
        let csv = format!(
            "{HEADER}{}\n{}{}{}",
            invalid_formula_row(7),
            csv_row(7, "C6 H6 O6 [H]", Polarity::Positive),
            csv_row(7, "C7 H8 O2", Polarity::Positive),
            invalid_formula_row(7),
        );
        let policy = skipping([(ComposerRowErrorKind::InvalidFormula, DropRow)]);
        insta::assert_snapshot!(read_policy(&csv, &ComposerReadOptions::default(), &policy), @r"
        peaks: 7×2
        polarity: Positive
        rows: read 4, accepted 2
        line 2: InvalidFormula, DropRow
        line 6: InvalidFormula, DropRow
        ");
    }

    #[test]
    fn unselected_errors_are_fatal_and_preserve_earlier_diagnostics() {
        let valid = csv_row(7, "C6 H6 O6 [H]", Polarity::Positive);
        let invalid_dbe = valid.replace(",3.5\n", ",9.0\n");
        let csv = format!(
            "{HEADER}{}{valid}{invalid_dbe}{valid}",
            invalid_formula_row(7)
        );
        let options = ComposerReadOptions::default();
        let mut policy = skipping([(ComposerRowErrorKind::InvalidFormula, DropRow)]);
        insta::assert_snapshot!(read_policy(&csv, &options, &policy), @r"
        error: line 4: DbeMismatch
        rows: read 3, accepted 1
        line 2: InvalidFormula, DropRow
        line 4: DbeMismatch, unhandled
        ");

        policy
            .skip
            .insert(ComposerRowErrorKind::DbeMismatch, DropRow);
        insta::assert_snapshot!(read_policy(&csv, &options, &policy), @r"
        peaks: 7×2
        polarity: Positive
        rows: read 4, accepted 2
        line 2: InvalidFormula, DropRow
        line 4: DbeMismatch, DropRow
        ");
    }

    #[test]
    fn recovery_handles_buffered_duplicates_and_orders_diagnostics_by_line() {
        let radical = csv_row(7, "C7 H8 O2", Polarity::Negative);
        let conflict = radical.replacen(",1,1,", ",2,1,", 1);
        let csv = format!(
            "{HEADER}{radical}{conflict}{}{}",
            invalid_formula_row(8),
            csv_row(9, "C6 H6 O6 [H]", Polarity::Negative),
        );
        let options = ComposerReadOptions {
            mz_check_tolerance_mz: 0.01,
            ..ComposerReadOptions::default()
        };
        let policy = skipping([
            (ComposerRowErrorKind::InvalidFormula, DropRow),
            (ComposerRowErrorKind::ConflictingPeakData, DropRow),
        ]);
        insta::assert_snapshot!(read_policy(&csv, &options, &policy), @r"
        peaks: 7×1 9×1
        polarity: Negative
        rows: read 4, accepted 2
        line 3: ConflictingPeakData, DropRow
        line 4: InvalidFormula, DropRow
        ");
    }

    #[test]
    fn recovery_can_return_an_empty_run_but_does_not_hide_file_errors() {
        let policy = skipping([(ComposerRowErrorKind::InvalidFormula, DropRow)]);
        let options = ComposerReadOptions::default();
        let csv = format!("{HEADER}{}", invalid_formula_row(7));
        insta::assert_snapshot!(read_policy(&csv, &options, &policy), @r"
        peaks: none
        rows: read 1, accepted 0
        line 2: InvalidFormula, DropRow
        ");

        insta::assert_snapshot!(read_policy("Formula\n", &options, &policy), @r#"
        error: MissingColumn("Peak #")
        rows: read 0, accepted 0
        "#);

        let options = ComposerReadOptions {
            mz_check_tolerance_mz: 0.01,
            ..ComposerReadOptions::default()
        };
        let csv = format!(
            "{HEADER}{}{}",
            csv_row(7, "C7 H8 O2", Polarity::Negative),
            invalid_formula_row(8)
        );
        insta::assert_snapshot!(read_policy(&csv, &options, &policy), @r"
        error: AmbiguousPolarity
        rows: read 2, accepted 0
        line 3: InvalidFormula, DropRow
        ");
    }

    #[test]
    fn dropping_assignments_keeps_unassigned_peaks_in_file_order() {
        let options = ComposerReadOptions {
            mz_check_tolerance_mz: 0.01,
            ..ComposerReadOptions::default()
        };
        // Peak 7 is held for polarity, so peak 8 must wait too to stay second.
        let valid = csv_row(9, "C6 H6 O6 [H]", Polarity::Negative);
        let (fields, _) = valid.trim_end().rsplit_once(',').unwrap();
        let bad_dbe = format!("{},9.0\n", fields.replacen("9,", "10,", 1));
        let csv = format!(
            "{HEADER}{}{}{valid}{bad_dbe}",
            csv_row(7, "C7 H8 O2", Polarity::Negative),
            invalid_formula_row(8),
        );
        let policy = skipping([
            (ComposerRowErrorKind::InvalidFormula, DropAssignment),
            (ComposerRowErrorKind::DbeMismatch, DropAssignment),
        ]);
        insta::assert_snapshot!(read_policy(&csv, &options, &policy), @r"
        peaks: 7×1 8×0 9×1 10×0
        polarity: Negative
        rows: read 4, accepted 2
        line 3: InvalidFormula, DropAssignment
        line 5: DbeMismatch, DropAssignment
        ");
    }

    #[test]
    fn dropping_an_assignment_needs_readable_peak_values() {
        let valid = csv_row(7, "C6 H6 O6 [H]", Polarity::Positive);
        let bad_intensity = valid.replacen(",1,1,", ",1,x,", 1);
        let csv = format!("{HEADER}{bad_intensity}");
        let policy = skipping([(ComposerRowErrorKind::InvalidNumber, DropAssignment)]);
        insta::assert_snapshot!(read_policy(&csv, &ComposerReadOptions::default(), &policy), @r"
        error: line 2: InvalidNumber
        rows: read 1, accepted 0
        line 2: InvalidNumber, unhandled
        ");
    }

    #[test]
    fn continuing_past_problems_reports_all_but_still_fails() {
        let valid = csv_row(9, "C6 H6 O6 [H]", Polarity::Positive);
        let bad_dbe = valid.replace(",3.5\n", ",9.0\n");
        let csv = format!(
            "{HEADER}{}{bad_dbe}{valid}{}",
            invalid_formula_row(7),
            invalid_formula_row(8),
        );
        let policy = ComposerReadPolicy {
            stop_for_problems: false,
            ..skipping([(ComposerRowErrorKind::InvalidFormula, DropRow)])
        };
        insta::assert_snapshot!(read_policy(&csv, &ComposerReadOptions::default(), &policy), @r"
        error: line 3: DbeMismatch
        rows: read 4, accepted 1
        line 2: InvalidFormula, DropRow
        line 3: DbeMismatch, unhandled
        line 5: InvalidFormula, DropRow
        ");
    }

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
            &ComposerReadPolicy::default(),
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
                class: Some(3),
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
            class: "",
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
            class: "",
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
    /// The DBE is 0 when an element has no valence.
    fn csv_row(peak_id: u64, formula: &str, polarity: Polarity) -> String {
        let (neutral, adduct) = split_adduct_suffix(formula).unwrap();
        let assignment = build_assignment(neutral, adduct, polarity).unwrap();
        let ion = assignment.ion();
        format!(
            "{peak_id},1,1,{mz:.6},{formula},{adduct},{dbe:.1}\n",
            mz = ion.mass_to_charge(),
            adduct = adduct.unwrap_or(""),
            dbe = ion.formula().dbe().unwrap_or(0.0),
        )
    }

    fn read_csv(
        csv: &str,
        polarity: impl Into<PolarityMode>,
        tolerance: f64,
    ) -> Result<Run, ComposerReadError> {
        let mut options = ComposerReadOptions::new("inline", polarity);
        options.mz_check_tolerance_mz = tolerance;
        read(
            std::io::Cursor::new(csv),
            &options,
            &ComposerReadPolicy::default(),
        )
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

    #[test]
    fn inferred_polarity_dbe_errors_report_the_polarity_that_fits_the_mz() {
        let row = csv_row(1, "C6 H6 O6 [H]", Polarity::Negative).replace(",4.5\n", ",5.5\n");
        assert!(matches!(
            read_csv(
                &format!("{HEADER}{row}"),
                PolarityMode::Infer,
                DEFAULT_MZ_CHECK_TOLERANCE_MZ
            ),
            Err(ComposerReadError::Row {
                source: ComposerRowError::DbeMismatch {
                    file: 5.5,
                    calculated: 4.5
                },
                ..
            })
        ));
    }
}
