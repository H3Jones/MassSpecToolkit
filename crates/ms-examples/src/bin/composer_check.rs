//! Reads every Composer `.csv` under the given files or directories with
//! inferred polarity and reports which ones fail, and why.
//!
//! A filename containing a `pos` or `neg` token is also compared with the
//! inferred polarity.

use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    fs::{self, File},
    path::{Path, PathBuf},
    process::ExitCode,
};

use ms_core::{ion::Charge, run::Polarity};
use ms_readers::readers::composer::{
    ComposerReadError, ComposerReadOptions, ComposerReadPolicy, ComposerReadReport, ComposerRepair,
    ComposerRowErrorKind, ComposerSkipAction, PolarityMode, read_with_report,
};

const USAGE: &str = "usage: composer_check [--drop-row <category,...>] \
    [--drop-assignment <category,...>] [--repair <repair,...>] [--keep-going] \
    <file-or-directory>...\n\
    categories: invalid-formula, invalid-number, invalid-adduct, adduct-mismatch,\n\
    assigned-mz-mismatch, dbe-mismatch, unknown-valence, polarity-mismatch, column-count,\n\
    conflicting-peak-data\n\
    repairs: trivalent-sodium-dbe, correct-isotope-masses, elements-from-class";

/// Command-line names for row error categories.
const CATEGORIES: [(&str, ComposerRowErrorKind); 10] = [
    ("column-count", ComposerRowErrorKind::ColumnCount),
    ("invalid-number", ComposerRowErrorKind::InvalidNumber),
    ("invalid-formula", ComposerRowErrorKind::InvalidFormula),
    ("adduct-mismatch", ComposerRowErrorKind::AdductMismatch),
    ("invalid-adduct", ComposerRowErrorKind::InvalidAdduct),
    (
        "assigned-mz-mismatch",
        ComposerRowErrorKind::AssignedMzMismatch,
    ),
    ("dbe-mismatch", ComposerRowErrorKind::DbeMismatch),
    ("unknown-valence", ComposerRowErrorKind::UnknownValence),
    ("polarity-mismatch", ComposerRowErrorKind::PolarityMismatch),
    (
        "conflicting-peak-data",
        ComposerRowErrorKind::ConflictingPeakData,
    ),
];

/// Command-line names for repairs.
const REPAIRS: [(&str, ComposerRepair); 3] = [
    ("trivalent-sodium-dbe", ComposerRepair::TrivalentSodiumDbe),
    ("elements-from-class", ComposerRepair::ElementsFromClass),
    (
        "correct-isotope-masses",
        ComposerRepair::CorrectIsotopeMasses,
    ),
];

fn repair_name(repair: ComposerRepair) -> &'static str {
    REPAIRS
        .iter()
        .find(|(_, candidate)| *candidate == repair)
        .map(|(name, _)| *name)
        .expect("every repair has a name")
}

fn category_name(kind: ComposerRowErrorKind) -> &'static str {
    CATEGORIES
        .iter()
        .find(|(_, category)| *category == kind)
        .map(|(name, _)| *name)
        .expect("every category has a name")
}

/// Per-category row error counts.
#[derive(Default)]
struct RowErrorCounts {
    drop_row: usize,
    drop_assignment: usize,
    unhandled: usize,
}

impl RowErrorCounts {
    fn total(&self) -> usize {
        self.drop_row + self.drop_assignment + self.unhandled
    }
}

fn main() -> ExitCode {
    let (roots, policy) = match parse_args(env::args_os().skip(1)) {
        Ok(args) => args,
        Err(error) => {
            eprintln!("{error}\n{USAGE}");
            return ExitCode::FAILURE;
        }
    };

    let mut files = Vec::new();
    for root in &roots {
        collect_csv(root, &mut files);
    }
    files.sort();

    let (mut ok, mut warned) = (0, 0);
    let mut failures: BTreeMap<String, usize> = BTreeMap::new();
    let mut row_errors: BTreeMap<ComposerRowErrorKind, RowErrorCounts> = BTreeMap::new();
    let mut repaired: BTreeMap<ComposerRepair, usize> = BTreeMap::new();
    let (mut rows_read, mut rows_accepted) = (0, 0);
    for path in &files {
        let mut report = ComposerReadReport::default();
        let result = check(path, &policy, &mut report);
        for (repair, count) in &report.repaired {
            *repaired.entry(*repair).or_default() += count;
        }
        for diagnostic in &report.diagnostics {
            let counts = row_errors.entry(diagnostic.kind).or_default();
            let (status, count) = match diagnostic.skipped {
                Some(ComposerSkipAction::DropRow) => ("SKIP  (drop row)", &mut counts.drop_row),
                Some(ComposerSkipAction::DropAssignment) => {
                    ("SKIP  (drop assignment)", &mut counts.drop_assignment)
                }
                None => ("ERROR", &mut counts.unhandled),
            };
            *count += 1;
            // When stopping, the one unhandled error is the FAIL message.
            if diagnostic.skipped.is_some() || !policy.stop_for_problems {
                println!(
                    "{status} {}: line {}: {}",
                    path.display(),
                    diagnostic.line,
                    diagnostic.message,
                );
            }
        }
        rows_read += report.rows_read;
        rows_accepted += report.rows_accepted;
        match result {
            Ok(message) => {
                ok += 1;
                let status = if report.skipped_rows() == 0 {
                    "ok  "
                } else {
                    warned += 1;
                    "WARN"
                };
                println!("{status}  {}: {message}", path.display());
            }
            Err((kind, message)) => {
                println!("FAIL  {}: {message}", path.display());
                *failures.entry(kind).or_default() += 1;
            }
        }
    }

    // On stderr so it reaches the console when stdout is redirected to a file.
    let failed: usize = failures.values().sum();
    let mut failures: Vec<_> = failures.into_iter().collect();
    failures.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let sum = |field: fn(&RowErrorCounts) -> usize| row_errors.values().map(field).sum::<usize>();
    let rows_dropped = sum(|counts| counts.drop_row);
    let assignments_dropped = sum(|counts| counts.drop_assignment);
    let rows_rejected =
        rows_read.saturating_sub(rows_accepted + rows_dropped + assignments_dropped);

    eprintln!("\nFiles");
    eprintln!("  {:>9}  scanned", files.len());
    eprintln!("  {ok:>9}  read ({warned} with skipped rows)");
    eprintln!("  {failed:>9}  failed");
    for (kind, count) in &failures {
        eprintln!("  {count:>13}  {kind}");
    }

    eprintln!("\nRows");
    eprintln!("  {rows_read:>9}  examined");
    eprintln!("  {rows_accepted:>9}  accepted");
    eprintln!("  {assignments_dropped:>9}  assignment dropped, peak kept");
    eprintln!("  {rows_dropped:>9}  row dropped");
    eprintln!("  {rows_rejected:>9}  not accepted (unhandled error or unread after one)");

    if !repaired.is_empty() {
        eprintln!("\nRepairs (accepted rows that needed one)");
        for (repair, count) in &repaired {
            eprintln!("  {count:>9}  {}", repair_name(*repair));
        }
    }

    if !row_errors.is_empty() {
        let mut row_errors: Vec<_> = row_errors.into_iter().collect();
        row_errors.sort_by(|a, b| b.1.total().cmp(&a.1.total()).then(a.0.cmp(&b.0)));
        eprintln!("\nRow errors (first error per rejected row)");
        eprintln!(
            "  {:<24} {:>9} {:>11} {:>9}",
            "category", "drop row", "drop assign", "unhandled"
        );
        for (kind, counts) in row_errors {
            eprintln!(
                "  {:<24} {:>9} {:>11} {:>9}",
                category_name(kind),
                counts.drop_row,
                counts.drop_assignment,
                counts.unhandled
            );
        }
    }
    if failures.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn parse_args(
    args: impl Iterator<Item = OsString>,
) -> Result<(Vec<PathBuf>, ComposerReadPolicy), String> {
    let mut roots = Vec::new();
    let mut policy = ComposerReadPolicy::default();
    let mut args = args;
    while let Some(arg) = args.next() {
        if arg == "--" {
            roots.extend(args.map(PathBuf::from));
            break;
        } else if arg == "--keep-going" {
            policy.stop_for_problems = false;
        } else if arg == "--repair" {
            let value = args
                .next()
                .ok_or("--repair requires a repair name")?
                .into_string()
                .map_err(|_| "--repair names must be valid text")?;
            for name in value.split(',') {
                let repair = REPAIRS
                    .iter()
                    .find(|(candidate, _)| *candidate == name)
                    .map(|(_, repair)| *repair)
                    .ok_or_else(|| format!("unknown repair {name:?}"))?;
                if !policy.repairs.contains(&repair) {
                    policy.repairs.push(repair);
                }
            }
        } else if arg == "--drop-row" || arg == "--drop-assignment" {
            let (flag, action) = if arg == "--drop-row" {
                ("--drop-row", ComposerSkipAction::DropRow)
            } else {
                ("--drop-assignment", ComposerSkipAction::DropAssignment)
            };
            let value = args
                .next()
                .ok_or(format!("{flag} requires a category"))?
                .into_string()
                .map_err(|_| format!("{flag} categories must be valid text"))?;
            for name in value.split(',') {
                let kind = CATEGORIES
                    .iter()
                    .find(|(category, _)| *category == name)
                    .map(|(_, kind)| *kind)
                    .ok_or_else(|| format!("unknown category {name:?}"))?;
                if policy
                    .skip
                    .insert(kind, action)
                    .is_some_and(|old| old != action)
                {
                    return Err(format!(
                        "{name} is given both --drop-row and --drop-assignment"
                    ));
                }
            }
        } else if arg.to_string_lossy().starts_with('-') {
            return Err(format!("unknown option {}", arg.to_string_lossy()));
        } else {
            roots.push(PathBuf::from(arg));
        }
    }
    if roots.is_empty() {
        return Err("at least one file or directory is required".to_string());
    }
    Ok((roots, policy))
}

fn collect_csv(path: &Path, files: &mut Vec<PathBuf>) {
    if path.is_dir() {
        let Ok(entries) = fs::read_dir(path) else {
            eprintln!("cannot read directory {}", path.display());
            return;
        };
        for entry in entries.flatten() {
            collect_csv(&entry.path(), files);
        }
    } else if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("csv"))
    {
        files.push(path.to_path_buf());
    }
}

/// On failure returns `(kind, message)`; `kind` groups the summary.
fn check(
    path: &Path,
    policy: &ComposerReadPolicy,
    report: &mut ComposerReadReport,
) -> Result<String, (String, String)> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let file = File::open(path).map_err(|error| ("I/O error".to_string(), error.to_string()))?;
    let result = read_with_report(
        file,
        &ComposerReadOptions::new(name.as_ref(), PolarityMode::Infer),
        policy,
    )
    .map_err(|failure| {
        *report = failure.report;
        (error_kind(&failure.error), failure.error.to_string())
    })?;
    *report = result.report;
    let run = result.run;

    let polarity = run
        .assignments()
        .and_then(|assignments| {
            (0..assignments.len())
                .find_map(|row| assignments.candidates(row).and_then(<[_]>::first))
        })
        .and_then(|assignment| match assignment.ion().charge() {
            Charge::Positive(_) => Some(Polarity::Positive),
            Charge::Negative(_) => Some(Polarity::Negative),
            Charge::Neutral => None,
        });

    if let (Some(inferred), Some(named)) = (polarity, polarity_from_name(&name)) {
        if inferred != named {
            return Err((
                "polarity disagrees with filename".to_string(),
                format!("inferred {inferred:?} but filename says {named:?}"),
            ));
        }
    }
    Ok(format!(
        "{} peaks, {polarity:?}, {} skipped rows",
        run.peak_count(),
        report.skipped_rows()
    ))
}

fn polarity_from_name(name: &str) -> Option<Polarity> {
    let tokens: Vec<String> = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .map(str::to_ascii_lowercase)
        .collect();
    let has = |token: &str| tokens.iter().any(|t| t == token);
    match (has("pos"), has("neg")) {
        (true, false) => Some(Polarity::Positive),
        (false, true) => Some(Polarity::Negative),
        _ => None,
    }
}

/// A summary label for the error, without row numbers or values.
fn error_kind(error: &ComposerReadError) -> String {
    match error {
        ComposerReadError::Io(_) => "I/O error".to_string(),
        ComposerReadError::MissingHeader => "missing header line".to_string(),
        ComposerReadError::MissingColumn(column) => format!("missing column {column:?}"),
        ComposerReadError::AmbiguousPolarity => "ambiguous polarity".to_string(),
        ComposerReadError::Run(error) => {
            // e.g. "row 186: duplicate source peak ID 2578"
            let message = error.to_string();
            let message = message
                .split_once(": ")
                .map_or(message.as_str(), |(_, rest)| rest);
            message
                .trim_end_matches(|c: char| c.is_ascii_digit() || c.is_whitespace())
                .to_string()
        }

        ComposerReadError::Row { source, .. } => category_name(source.kind()).to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_explicit_skip_actions_without_changing_the_default() {
        let (_, policy) = parse_args(["file.csv"].map(OsString::from).into_iter()).unwrap();
        assert_eq!(policy, ComposerReadPolicy::default());
        let (paths, policy) = parse_args(
            [
                "--drop-row",
                "invalid-formula,dbe-mismatch",
                "--drop-row",
                "invalid-formula",
                "--drop-assignment",
                "invalid-adduct",
                "--repair",
                "trivalent-sodium-dbe",
                "--keep-going",
                "file.csv",
            ]
            .map(OsString::from)
            .into_iter(),
        )
        .unwrap();
        assert_eq!(paths, [PathBuf::from("file.csv")]);
        assert_eq!(policy.repairs, [ComposerRepair::TrivalentSodiumDbe]);
        assert_eq!(
            policy.skip,
            BTreeMap::from([
                (
                    ComposerRowErrorKind::InvalidFormula,
                    ComposerSkipAction::DropRow
                ),
                (
                    ComposerRowErrorKind::DbeMismatch,
                    ComposerSkipAction::DropRow
                ),
                (
                    ComposerRowErrorKind::InvalidAdduct,
                    ComposerSkipAction::DropAssignment
                ),
            ])
        );
        assert!(!policy.stop_for_problems);
    }

    #[test]
    fn rejects_invalid_skip_options_instead_of_silently_ignoring_them() {
        for args in [
            vec!["--drop-row", "unknown", "file.csv"],
            vec!["--repair", "unknown", "file.csv"],
            vec!["file.csv", "--drop-assignment"],
            vec!["--drop-row", "invalid-formula"],
            vec!["--skip", "invalid-formula", "file.csv"],
            vec![
                "--drop-row",
                "dbe-mismatch",
                "--drop-assignment",
                "dbe-mismatch",
                "file.csv",
            ],
        ] {
            assert!(parse_args(args.into_iter().map(OsString::from)).is_err());
        }
        let (paths, _) = parse_args(["--", "-file.csv"].map(OsString::from).into_iter()).unwrap();
        assert_eq!(paths, [PathBuf::from("-file.csv")]);
    }
}
