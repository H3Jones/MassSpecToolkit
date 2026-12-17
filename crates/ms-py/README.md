# ms-py

Python bindings for `ms-core`, built with PyO3 and maturin. The distribution is
named `ms-py`; import it as `ms_py`. Requires Python 3.10+ and a Rust toolchain
supporting edition 2024 to build from source. Wheels use CPython's stable ABI.
The public Python package re-exports the native API from `ms_py._core`; Python
helpers such as plotting live alongside it in `python/ms_py`.

## Development

Install [uv](https://docs.astral.sh/uv/getting-started/installation/), then run
from this directory:

```sh
uv sync
uv run python -m unittest discover -s tests -v
```

`uv sync` creates `.venv` and builds an editable installation using maturin.
No environment activation or Python runtime dependencies are required.

Rebuild the extension after Rust changes:

```sh
uv sync --reinstall-package ms-py
```

Build a release wheel or source distribution:

```sh
uv run --with "maturin>=1.9,<2" maturin build --release
uv run --with "maturin>=1.9,<2" maturin sdist
```

Artifacts are written to the workspace's `target/wheels` directory. Install a
wheel with `uv pip install <wheel-path>` into an existing virtual environment
(create one with `uv venv` if needed). Type hints ship with the wheel.

From the repository root, run `cargo check --workspace`,
`cargo test --workspace`, and `cargo fmt --all -- --check` for Rust validation.

## Example scripts

Run the scripts in [examples](examples) from this directory after `uv sync`.
Both accept a formula argument and print the result as formatted JSON:

```sh
uv run python examples/parse_formula.py "C6H12O6"
uv run python examples/parse_formula.py "^13CH4"
uv run python examples/isotope_distribution.py "H2O"
uv run python examples/isotope_distribution.py "H2O" --charge 1 --coverage 1
uv run python examples/isotope_distribution.py "C10H20O5" --coverage 0.999 --max-states 100000
```

Use `--help` to see arguments. Invalid formulas or failed calculations print an
error to stderr and exit with a nonzero status. Neutral mass-to-charge values
appear as `null`.

`read_txt.py` reads a text peak list (guessing its layout) and prints the peaks,
or an RT selection in seconds, as JSON:

```sh
uv run python examples/read_txt.py ../ms-readers/tests/fixtures/rt_peaks.csv
uv run python examples/read_txt.py ../ms-readers/tests/fixtures/rt_peaks.csv --rt-unit minutes --rt 330 330
```

## API

```python
import ms_py

water = ms_py.parse_formula("H2O")
print(water.formula, water.mass, water.dbe)
print([(atom.symbol, atom.count) for atom in water.atom_counts])

ion = ms_py.evaluate_ion("H2O", charge=1)
print(ion.mass_to_charge)

split = ms_py.mass_split("C2H6O", "CH4")
print(split.formula_a_only.formula)  # CH2O
print(split.mass_difference)  # signed: formula_a - formula_b

distribution = ms_py.fine_isotope_distribution(
    "H2O", charge=1, coverage=0.9999, max_states=200_000
)
for peak in distribution.peaks:
    print(peak.label, peak.mass, peak.mass_to_charge, peak.abundance)
```

- `parse_formula(input)` returns a `FormulaResult` with the core's `formula` string,
  monoisotopic `mass`, `dbe`, and `atom_counts`. `dbe` uses each element's
  lowest common valence (Na = 1, S = 2, P = 3) and is `None` for elements
  without one, such as transition metals. Explicit isotopes use the core
  syntax, e.g. `^13CH4`, or a bare mass number as the first token of the
  formula or a group, or after whitespace, e.g. `C24 13C1 H38`. Element order
  is preserved, not converted to Hill order.
- Each `AtomCount` has `symbol`, `mass_number`, `isotope_was_specified`,
  `atom_ram`, `count`, and `total_mass`.
- `evaluate_ion(input, charge=0)` returns an `IonResult` with the formula
  fields plus `charge` and `mass_to_charge`. Charges range from -255 to 255.
  Mass includes electron-mass correction; neutral mass-to-charge is `None`.
  Charge does not add or remove atoms (e.g. it does not add a proton).
- `mass_split(formula_a, formula_b)` returns a `MassSplitResult` with both
  parsed formulas, `formula_a_only`, `formula_b_only`, and signed
  `mass_difference`. Empty components are `None`.
- `fine_isotope_distribution(input, charge=0, *, coverage=0.9999,
  max_states=200_000)` returns a `FineIsotopeDistributionResult` with `charge`,
  `retained_probability`, and mass-sorted `peaks`. Each `FineIsotopePeakResult`
  has `label`, electron-corrected `mass`, `mass_to_charge` (`None` for neutral),
  and absolute `abundance`. Abundances are not renormalized after pruning.
  Coverage must be finite and in `(0, 1]`; `1` requests exhaustive expansion.
  The expensive distribution calculation releases the GIL.

Results have read-only attributes. Collection getters return fresh lists;
changing those lists does not change the underlying result.
`ELECTRON_MASS` (in atomic mass units) and `__version__` are also exported.

Invalid formulas, unsupported charges, invalid distribution options, and missing
natural-abundance data raise `ValueError`. Exhausted state limits raise
`RuntimeError` with the best probability coverage retained at the failing
calculation step; numerical distribution failures also raise `RuntimeError`.
Wrong argument types raise `TypeError`; integers outside the binding's native
range raise `OverflowError`.
Unlike the browser binding, this API never retries with lower coverage:
increase `max_states` or explicitly reduce `coverage` when a calculation
exceeds the state limit.

## Reading spectra

```python
import ms_py

run = ms_py.Run.from_text_file("peaks.csv", rt_unit="minutes")  # layout guessed
print(run.peak_count, run.summary.rt_bounds)  # RT in seconds
selected = run.get_rt_slice(330.0, 330.0)  # exact RT in seconds
region = run.get_rt_range(300.0, 360.0)  # start <= RT < end
filtered = run.get_intensity_slice(minimum=1e5)
print(selected.peak_ids, selected.mz, selected.intensity, selected.peak_rt)

layout = ms_py.TxtFormat(skip_lines=1, column_count=19, mz_column=1, intensity_column=2)
composer = ms_py.Run.from_text_file("export.csv", layout)
```

- `Run.from_text_file(path, format=None, *, rt_unit=None, source_id=None)` reads
  a text peak list into a flat `Run`. `ms_py.read_txt()` remains available with
  the same arguments. Without `format`, `guess_txt_format(path)` infers
  the layout from headers such as `m/z`, `intensity`, `rt` and `snr`; otherwise
  pass a `TxtFormat` (zero-based columns, `delimiter` one character or
  `"whitespace"`). `rt_unit` is the file's RT unit (`"seconds"`, the default,
  `"minutes"` or `"milliseconds"`); RTs are stored and queried in seconds.
  `source_id` defaults to the filename.
- `Run` mirrors the Rust `ms_core::run::Run`: `layout`, `schema`, `source`,
  `summary`, `peak_count`, `scan_count`, `is_empty`, the columns `mz`,
  `intensity`, `signal_to_noise`, `peak_rt` and `peak_ids`, plus `peak(row)` and
  `peaks()` returning `Peak` values. Absent optional columns are `None`.
- `get_rt_slice(minimum, maximum)` selects inclusive RT bounds in seconds;
  `get_rt_range(start, end)` remains half-open. `get_ms_level(level)` selects
  scans and raises `ValueError` for flat text runs.
- `get_mz_slice(minimum, maximum)` and `get_intensity_slice(minimum, maximum)`
  return new runs retaining peaks within inclusive, finite, nonnegative bounds.
  Intensity bounds use the original measurement scale. Either bound may be
  omitted for all three slice methods.

Columns are returned as fresh lists. Missing files raise `FileNotFoundError`
(an `OSError`); invalid layouts, malformed data, unsupported units, invalid
queries or a missing RT column raise `ValueError`. Reading releases the GIL.
Scan-based runs (e.g. mzML) and per-scan `spectra()` are not exposed yet.

## Plotting

Plotting needs the optional extra: `pip install ms-py[plot]` (or
`uv sync --extra plot`). 

```python
plot = run.get_rt_slice(330.0, 330.0).plot_spectrum()  # or style="profile"
plot.label(title="Sample").show()  # or .save("spectrum.png"), or .on(ax).plot()
run.get_rt_slice(330.0, 330.0).plot_spectrum(bins=1000).show()
run.plot_rt_mz().show()  # peak RT against m/z, coloured by intensity
```

- Methods return an unrendered `seaborn.objects.Plot`; nothing is displayed
  until you call `.show()`, `.save()` or let a notebook render it.
- By default every peak is drawn as measured. For a static, faster sticks plot,
  `bins` selects the strongest peak per m/z bin (capped at 1,000); optional
  `mz_range=(min, max)` sets its inclusive range. The title reports the displayed
  and visible counts. Replot with a new range to inspect a zoomed region.
- `plot_spectrum` refuses runs spanning several RTs or scans; select one with
  `get_rt_slice()` first.
