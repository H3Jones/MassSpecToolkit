//! Reads every Composer `.csv` under the given files or directories with
//! inferred polarity and reports which ones fail, and why.
//!
//! A filename containing a `pos` or `neg` token is also compared with the
//! inferred polarity.

use std::{
    collections::BTreeMap,
    env,
    fs::{self, File},
    path::{Path, PathBuf},
    process::ExitCode,
};

use ms_core::{ion::Charge, run::Polarity};
use ms_readers::readers::composer::{
    ComposerReadError, ComposerReadOptions, ComposerRowError, PolarityMode, read,
};

fn main() -> ExitCode {
    let roots: Vec<PathBuf> = env::args_os().skip(1).map(PathBuf::from).collect();
    if roots.is_empty() {
        eprintln!("usage: composer_check <file-or-directory>...");
        return ExitCode::FAILURE;
    }

    let mut files = Vec::new();
    for root in &roots {
        collect_csv(root, &mut files);
    }
    files.sort();

    let mut ok = 0;
    let mut failures: BTreeMap<String, usize> = BTreeMap::new();
    for path in &files {
        match check(path) {
            Ok(message) => {
                ok += 1;
                println!("ok    {}: {message}", path.display());
            }
            Err((kind, message)) => {
                println!("FAIL  {}: {message}", path.display());
                *failures.entry(kind).or_default() += 1;
            }
        }
    }

    // On stderr so it reaches the console when stdout is redirected to a file.
    eprintln!("\n{ok}/{} files read", files.len());
    for (kind, count) in &failures {
        eprintln!("  {count} x {kind}");
    }
    if failures.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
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
fn check(path: &Path) -> Result<String, (String, String)> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let file = File::open(path).map_err(|error| ("I/O error".to_string(), error.to_string()))?;
    let run = read(
        file,
        &ComposerReadOptions::new(name.as_ref(), PolarityMode::Infer),
    )
    .map_err(|error| (error_kind(&error), error.to_string()))?;

    let polarity = run
        .assignments()
        .and_then(|assignments| assignments.candidates(0))
        .and_then(|candidates| candidates.first())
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
    Ok(format!("{} peaks, {polarity:?}", run.peak_count()))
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
        ComposerReadError::Row { source, .. } => match source {
            ComposerRowError::ConflictingPeakData { .. } => "conflicting peak data".to_string(),
            ComposerRowError::ColumnCount { .. } => "column count".to_string(),
            ComposerRowError::InvalidNumber { column, .. } => format!("invalid {column}"),
            ComposerRowError::Formula(_) => "invalid formula".to_string(),
            ComposerRowError::AdductMismatch { .. } => "adduct column mismatch".to_string(),
            ComposerRowError::Adduct(error) => format!("invalid adduct: {error}"),
            ComposerRowError::AssignedMzMismatch { .. } => "assigned m/z mismatch".to_string(),
            ComposerRowError::DbeMismatch { .. } => "DBE mismatch".to_string(),
            ComposerRowError::PolarityMismatch { .. } => "polarity mismatch".to_string(),
        },
    }
}
