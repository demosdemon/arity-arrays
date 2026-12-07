//! Render grouped-bar comparison SVGs from normalized measurements.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use plotters::prelude::*;

use crate::bench_id::BenchId;
use crate::bench_id::Cell;
use crate::ingest::Measurement;

/// op -> subject -> value (ns, or % change). The renderer is value-agnostic.
type Grouped = BTreeMap<String, BTreeMap<String, f64>>;

const fn cell_slug(cell: Cell) -> &'static str {
    match cell {
        Cell::A => "cell_a",
        Cell::B => "cell_b",
    }
}

/// Horizontal span of subject `si` (of `n_sub`) within an op's unit-width slot
/// `[0.0, 1.0)`. Returns `(x0, x1)` as fractions to be offset by the integer op
/// index. Kept pure and separate so the no-zero-width-bar invariant is unit
/// tested directly, independent of SVG rendering.
#[expect(
    clippy::cast_precision_loss,
    reason = "subject indices are < 6; f64 represents them exactly"
)]
fn bar_span(_oi: usize, si: usize, n_sub: usize) -> (f64, f64) {
    let n = n_sub.max(1) as f64;
    let slot = 0.8 / n; // 0.1 padding on each side of the slot
    let x0 = slot.mul_add(si as f64, 0.1);
    (x0, x0 + slot)
}

/// Reduce single-op measurements to cell -> op -> subject -> value, keeping the
/// value at the largest occupancy seen for each (cell, op, subject).
fn group_single_ops(measurements: &[Measurement]) -> BTreeMap<Cell, Grouped> {
    let mut max_occ: BTreeMap<(Cell, String, String), usize> = BTreeMap::new();
    let mut out: BTreeMap<Cell, Grouped> = BTreeMap::new();
    for m in measurements {
        if let BenchId::Single {
            cell,
            op,
            subject,
            occupancy,
        } = &m.id
        {
            let key = (*cell, op.clone(), subject.clone());
            let seen = max_occ.entry(key).or_insert(0);
            if *occupancy >= *seen {
                *seen = *occupancy;
                out.entry(*cell)
                    .or_default()
                    .entry(op.clone())
                    .or_default()
                    .insert(subject.clone(), m.nanos);
            }
        }
    }
    out
}

/// Reduce workload measurements to cell -> op -> subject -> nanos.
fn group_workload(measurements: &[Measurement]) -> BTreeMap<Cell, Grouped> {
    let mut out: BTreeMap<Cell, Grouped> = BTreeMap::new();
    for m in measurements {
        if let BenchId::Workload { cell, op, subject } = &m.id {
            out.entry(*cell)
                .or_default()
                .entry(op.clone())
                .or_default()
                .insert(subject.clone(), m.nanos);
        }
    }
    out
}

/// Reduce convert measurements to op -> `cell_slug` -> nanos, at the largest
/// occupancy seen per (op, cell).
fn group_convert(measurements: &[Measurement]) -> Grouped {
    let mut max_occ: BTreeMap<(String, Cell), usize> = BTreeMap::new();
    let mut out: Grouped = BTreeMap::new();
    for m in measurements {
        if let BenchId::Convert {
            op,
            cell,
            occupancy,
        } = &m.id
        {
            let seen = max_occ.entry((op.clone(), *cell)).or_insert(0);
            if *occupancy >= *seen {
                *seen = *occupancy;
                out.entry(op.clone())
                    .or_default()
                    .insert(cell_slug(*cell).to_owned(), m.nanos);
            }
        }
    }
    out
}

/// Reduce construct measurements to cell -> occupancy label -> route -> nanos.
///
/// Every occupancy is kept, rather than only the largest as the single-op and
/// convert families keep. `collect` stages its elements through a full-width
/// temporary, whose cost does not shrink with occupancy, so that fixed cost
/// dominates at low occupancy; the other routes stage no temporary. Collapsing
/// to the largest occupancy would hide exactly the points where that fixed
/// cost weighs most. The construct table and compare renderers keep every
/// occupancy for the same reason.
///
/// The occupancy label is right-aligned to three characters, so the `Grouped`
/// map's lexicographic key order is numeric order (a space sorts before a
/// digit) and the chart's x-axis runs in ascending occupancy. That holds while
/// every occupancy is below 1000; the largest arity is 256.
fn group_construct(measurements: &[Measurement]) -> BTreeMap<Cell, Grouped> {
    let mut out: BTreeMap<Cell, Grouped> = BTreeMap::new();
    for m in measurements {
        if let BenchId::Construct {
            route,
            cell,
            occupancy,
        } = &m.id
        {
            out.entry(*cell)
                .or_default()
                .entry(format!("{occupancy:>3}"))
                .or_default()
                .insert(route.clone(), m.nanos);
        }
    }
    out
}

/// Reduce trie measurements to `(arity, op)` -> shape -> store -> nanos, one
/// `Grouped` per `(arity, op)` for a grouped-bar SVG whose x-axis is shape and
/// whose bars are stores.
fn group_trie(measurements: &[Measurement]) -> BTreeMap<(String, String), Grouped> {
    let mut out: BTreeMap<(String, String), Grouped> = BTreeMap::new();
    for m in measurements {
        if let BenchId::Trie {
            arity,
            op,
            store,
            shape,
        } = &m.id
        {
            out.entry((arity.to_string(), op.clone()))
                .or_default()
                .entry(shape.clone())
                .or_default()
                .insert(store.clone(), m.nanos);
        }
    }
    out
}

/// Per-(cell, op, subject) `(before, after)` value pairs, unioned across both
/// measurement sets. A pair present on only one side carries `None` for the
/// other — the join never drops a one-sided bench id.
pub type Paired = BTreeMap<String, BTreeMap<String, (Option<f64>, Option<f64>)>>;

/// Join two single-op measurement sets into `(before, after)` pairs keyed by
/// the union of both sides' `(op, subject)` keys. Pure; unit tested.
pub fn join_single_ops(before: &[Measurement], after: &[Measurement]) -> BTreeMap<Cell, Paired> {
    let mut out: BTreeMap<Cell, Paired> = BTreeMap::new();
    for (cell, ops) in group_single_ops(before) {
        for (op, subjects) in ops {
            for (subject, v) in subjects {
                out.entry(cell)
                    .or_default()
                    .entry(op.clone())
                    .or_default()
                    .entry(subject)
                    .or_insert((None, None))
                    .0 = Some(v);
            }
        }
    }
    for (cell, ops) in group_single_ops(after) {
        for (op, subjects) in ops {
            for (subject, v) in subjects {
                out.entry(cell)
                    .or_default()
                    .entry(op.clone())
                    .or_default()
                    .entry(subject)
                    .or_insert((None, None))
                    .1 = Some(v);
            }
        }
    }
    out
}

/// Write the absolute-ns grouped-bar SVGs: one per cell for single-op and for
/// workload, one `convert.svg`, one `construct-<cell>.svg` per cell, and one
/// `trie-<arity>-<op>.svg` per (arity, op).
///
/// # Errors
/// Returns an error if the output directory cannot be created or an SVG cannot
/// be rendered/written.
pub fn write_charts(measurements: &[Measurement], out_dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
    std::fs::create_dir_all(out_dir).with_context(|| format!("create {}", out_dir.display()))?;
    let mut written = Vec::new();
    for (cell, ops) in &group_single_ops(measurements) {
        let path = out_dir.join(format!("{}-single-op.svg", cell_slug(*cell)));
        render_grouped(
            &path,
            &format!("{} single-op (ns, lower is better)", cell_slug(*cell)),
            "ns",
            ops,
        )?;
        written.push(path);
    }
    for (cell, ops) in &group_workload(measurements) {
        let path = out_dir.join(format!("{}-workload.svg", cell_slug(*cell)));
        render_grouped(
            &path,
            &format!("{} workload (ns, lower is better)", cell_slug(*cell)),
            "ns",
            ops,
        )?;
        written.push(path);
    }
    let convert = group_convert(measurements);
    if !convert.is_empty() {
        let path = out_dir.join("convert.svg");
        render_grouped(
            &path,
            "convert pack/unpack (ns, lower is better)",
            "ns",
            &convert,
        )?;
        written.push(path);
    }
    for (cell, occupancies) in &group_construct(measurements) {
        let path = out_dir.join(format!("construct-{}.svg", cell_slug(*cell)));
        render_grouped(
            &path,
            &format!("{} construct (ns, lower is better)", cell_slug(*cell)),
            "ns",
            occupancies,
        )?;
        written.push(path);
    }
    for ((arity, op), groups) in &group_trie(measurements) {
        let path = out_dir.join(format!("trie-{arity}-{op}.svg"));
        render_grouped(
            &path,
            &format!("trie {arity} {op} (ns, lower is better)"),
            "ns",
            groups,
        )?;
        written.push(path);
    }
    Ok(written)
}

/// Write one run-vs-baseline delta SVG per cell (% change, after vs before).
///
/// # Errors
/// Returns an error if the output directory cannot be created or an SVG cannot
/// be rendered/written.
pub fn write_delta(
    before: &[Measurement],
    after: &[Measurement],
    out_dir: &Path,
) -> anyhow::Result<Vec<PathBuf>> {
    std::fs::create_dir_all(out_dir).with_context(|| format!("create {}", out_dir.display()))?;
    let mut written = Vec::new();
    for (cell, ops) in join_single_ops(before, after) {
        let mut pct: Grouped = BTreeMap::new();
        for (op, subjects) in ops {
            for (subject, (bv, av)) in subjects {
                if let (Some(bv), Some(av)) = (bv, av)
                    && bv != 0.0
                {
                    pct.entry(op.clone())
                        .or_default()
                        .insert(subject, (av - bv) / bv * 100.0);
                }
            }
        }
        let path = out_dir.join(format!("{}-delta.svg", cell_slug(cell)));
        render_grouped(
            &path,
            &format!(
                "{} single-op Δ vs baseline (%, lower is better)",
                cell_slug(cell)
            ),
            "% change",
            &pct,
        )?;
        written.push(path);
    }
    Ok(written)
}

/// Render a grouped-bar SVG: x = op, bars = subjects, y = value. The y-domain
/// spans `0` so positive and negative (delta) values both read against a zero
/// baseline.
fn render_grouped(path: &Path, caption: &str, y_desc: &str, ops: &Grouped) -> anyhow::Result<()> {
    draw_grouped(path, caption, y_desc, ops).with_context(|| format!("render {}", path.display()))
}

/// The drawing body of [`render_grouped`], split out so every way plotters can
/// fail is attributed to the chart being rendered.
#[expect(
    clippy::cast_precision_loss,
    reason = "op count is tiny (< 8); f64 represents the axis bound exactly"
)]
#[expect(
    clippy::cast_sign_loss,
    clippy::cast_possible_truncation,
    reason = "x is a plotters tick value in [0, n_ops); fract guard in the formatter ensures it is non-negative and integral before the cast"
)]
fn draw_grouped(path: &Path, caption: &str, y_desc: &str, ops: &Grouped) -> anyhow::Result<()> {
    let subjects: BTreeSet<String> = ops.values().flat_map(|s| s.keys().cloned()).collect();
    let subjects: Vec<String> = subjects.into_iter().collect();
    let op_names: Vec<String> = ops.keys().cloned().collect();
    let n_ops = op_names.len().max(1);

    let values: Vec<f64> = ops.values().flat_map(|s| s.values().copied()).collect();
    let max = values.iter().copied().fold(f64::MIN, f64::max);
    let min = values.iter().copied().fold(f64::MAX, f64::min);
    let (min, max) = if values.is_empty() {
        (0.0, 1.0)
    } else {
        (min, max)
    };
    let lo = min.min(0.0);
    let hi = max.max(0.0);
    let pad = ((hi - lo) * 0.1).max(1.0);
    let y_range = (lo - if lo < 0.0 { pad } else { 0.0 })..(hi + pad);

    let root = SVGBackend::new(path, (900, 480)).into_drawing_area();
    root.fill(&WHITE).context("fill the background")?;

    // Float x-domain so manually-positioned grouped bars keep sub-integer
    // widths. (An integer domain truncates neighbouring bars to width 0.)
    let mut chart = ChartBuilder::on(&root)
        .caption(caption, ("sans-serif", 20))
        .margin(16)
        .x_label_area_size(48)
        .y_label_area_size(56)
        .build_cartesian_2d(0.0_f64..(n_ops as f64), y_range)
        .context("build the chart axes")?;

    chart
        .configure_mesh()
        .y_desc(y_desc)
        // Request more tick slots than there are ops so plotters' "nice" tick
        // selection is forced to include every integer position in [0, n_ops).
        .x_labels(n_ops * 2 + 1)
        // Emit an op label only at integer positions; return empty string for
        // any fractional ticks plotters may insert between integers.
        .x_label_formatter(&|x| {
            if x.fract().abs() < 1e-9 {
                op_names.get(*x as usize).cloned().unwrap_or_default()
            } else {
                String::new()
            }
        })
        .draw()
        .context("draw the mesh")?;

    let n_sub = subjects.len().max(1);
    for (si, subject) in subjects.iter().enumerate() {
        let color = Palette99::pick(si).to_rgba();
        chart
            .draw_series(op_names.iter().enumerate().filter_map(|(oi, op)| {
                let value = *ops.get(op)?.get(subject)?;
                let (f0, f1) = bar_span(oi, si, n_sub);
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "op index is tiny; f64 represents it exactly"
                )]
                let base = oi as f64;
                Some(Rectangle::new(
                    [(base + f0, 0.0), (base + f1, value)],
                    color.filled(),
                ))
            }))
            .with_context(|| format!("draw the {subject} series"))?
            .label(subject.clone())
            .legend(move |(x, y)| Rectangle::new([(x, y - 5), (x + 10, y + 5)], color.filled()));
    }
    chart
        .configure_series_labels()
        .background_style(WHITE.mix(0.8))
        .border_style(BLACK)
        .draw()
        .context("draw the series labels")?;
    root.present().context("write the SVG")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bench_id::BenchId;
    use crate::bench_id::Cell;

    fn sample() -> Vec<Measurement> {
        vec![
            Measurement::point(
                BenchId::Single {
                    cell: Cell::A,
                    op: "get_hit".to_owned(),
                    subject: "PackedArray".to_owned(),
                    occupancy: 16,
                },
                1.1,
            ),
            Measurement::point(
                BenchId::Single {
                    cell: Cell::A,
                    op: "get_hit".to_owned(),
                    subject: "FixedArray".to_owned(),
                    occupancy: 16,
                },
                0.7,
            ),
        ]
    }

    // Directly guards the zero-width-bar defect: with an integer x-axis and
    // `as usize`-truncated offsets, neighbouring bars collapse to width 0. The
    // float span must stay strictly positive for any realistic subject count.
    #[test]
    fn bar_spans_are_positive_for_all_widths() {
        for n_sub in 1..=6 {
            for si in 0..n_sub {
                let (x0, x1) = bar_span(0, si, n_sub);
                assert!(x1 > x0, "n_sub={n_sub} si={si}: zero/negative width");
                assert!(
                    x0 >= 0.0 && x1 <= 1.0,
                    "bars must stay within their op slot"
                );
            }
        }
    }

    #[test]
    fn writes_valid_svg() {
        let dir = std::env::temp_dir().join("xtask-charts-test");
        std::fs::create_dir_all(&dir).unwrap();
        let written = write_charts(&sample(), &dir).expect("charts");
        assert!(!written.is_empty(), "at least one chart written");
        let svg = std::fs::read_to_string(&written[0]).unwrap();
        assert!(svg.contains("<svg"), "output is an SVG document");
        assert!(svg.contains("PackedArray"), "subject label present");
    }

    #[test]
    fn join_single_ops_unions_both_sides() {
        let before = vec![
            Measurement::point(
                BenchId::Single {
                    cell: Cell::A,
                    op: "get_hit".to_owned(),
                    subject: "PackedArray".to_owned(),
                    occupancy: 16,
                },
                1.1,
            ),
            Measurement::point(
                BenchId::Single {
                    cell: Cell::A,
                    op: "get_hit".to_owned(),
                    subject: "Removed".to_owned(),
                    occupancy: 16,
                },
                9.9,
            ),
        ];
        let after = vec![
            Measurement::point(
                BenchId::Single {
                    cell: Cell::A,
                    op: "get_hit".to_owned(),
                    subject: "PackedArray".to_owned(),
                    occupancy: 16,
                },
                2.2,
            ),
            Measurement::point(
                BenchId::Single {
                    cell: Cell::A,
                    op: "get_hit".to_owned(),
                    subject: "New".to_owned(),
                    occupancy: 16,
                },
                3.3,
            ),
        ];
        let joined = join_single_ops(&before, &after);
        let ops = &joined[&Cell::A]["get_hit"];
        assert_eq!(ops["PackedArray"], (Some(1.1), Some(2.2)));
        assert_eq!(ops["Removed"], (Some(9.9), None));
        assert_eq!(ops["New"], (None, Some(3.3)));
    }

    #[test]
    fn writes_workload_and_convert_charts() {
        use crate::bench_id::BenchId;
        use crate::bench_id::Cell;
        let ms = vec![
            Measurement::point(
                BenchId::Single {
                    cell: Cell::A,
                    op: "get_hit".to_owned(),
                    subject: "PackedArray".to_owned(),
                    occupancy: 16,
                },
                1.1,
            ),
            Measurement::point(
                BenchId::Workload {
                    cell: Cell::A,
                    op: "build".to_owned(),
                    subject: "GappedArray".to_owned(),
                },
                42.0,
            ),
            Measurement::point(
                BenchId::Convert {
                    op: "pack".to_owned(),
                    cell: Cell::A,
                    occupancy: 16,
                },
                9.0,
            ),
        ];
        let dir = std::env::temp_dir().join("xtask-charts-families-test");
        std::fs::create_dir_all(&dir).unwrap();
        let written = write_charts(&ms, &dir).expect("charts");
        let names: Vec<String> = written
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().any(|n| n == "cell_a-single-op.svg"),
            "single-op svg"
        );
        assert!(
            names.iter().any(|n| n == "cell_a-workload.svg"),
            "workload svg"
        );
        assert!(names.iter().any(|n| n == "convert.svg"), "convert svg");
        let workload = std::fs::read_to_string(dir.join("cell_a-workload.svg")).unwrap();
        assert!(workload.contains("GappedArray"), "workload subject present");
    }

    fn construct(route: &str, cell: Cell, occupancy: usize, nanos: f64) -> Measurement {
        Measurement::point(
            BenchId::Construct {
                route: route.to_owned(),
                cell,
                occupancy,
            },
            nanos,
        )
    }

    #[test]
    fn writes_construct_charts() {
        let mut ms = vec![
            construct("collect", Cell::A, 1, 10.0),
            construct("builder", Cell::A, 1, 5.0),
        ];
        // Out of order, so the x-axis order below comes from the label padding.
        for occ in [256, 16, 128, 1] {
            ms.push(construct("collect", Cell::B, occ, 300.0));
            ms.push(construct("builder", Cell::B, occ, 200.0));
        }
        let dir = std::env::temp_dir().join("xtask-charts-construct-test");
        std::fs::create_dir_all(&dir).unwrap();
        let written = write_charts(&ms, &dir).expect("charts");
        let names: Vec<String> = written
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().any(|n| n == "construct-cell_a.svg"),
            "cell A construct svg"
        );
        assert!(
            names.iter().any(|n| n == "construct-cell_b.svg"),
            "cell B construct svg"
        );
        let svg = std::fs::read_to_string(dir.join("construct-cell_b.svg")).unwrap();
        assert!(svg.contains("<svg"), "output is an SVG document");
        assert!(svg.contains("builder"), "route label present");
        // The x-axis labels are the only centered `<text>` nodes holding a
        // number, emitted left to right. Trim the label padding, as an SVG
        // renderer's default whitespace handling does, and expect ascending
        // occupancy.
        let x_labels: Vec<usize> = svg
            .split("<text ")
            .skip(1)
            .filter_map(|node| {
                let (attrs, rest) = node.split_once('>')?;
                let (content, _) = rest.split_once("</text>")?;
                attrs
                    .contains(r#"text-anchor="middle""#)
                    .then(|| content.trim().parse().ok())?
            })
            .collect();
        assert_eq!(x_labels, [1, 16, 128, 256], "x-axis in ascending occupancy");
    }

    #[test]
    fn construct_groups_sort_numerically() {
        // Inserted out of order: the label padding, not insertion order, has
        // to put the occupancies in numeric order.
        let ms: Vec<Measurement> = [256, 16, 128, 1]
            .into_iter()
            .map(|occ| construct("collect", Cell::B, occ, 1.0))
            .collect();
        let grouped = group_construct(&ms);
        let occupancies: Vec<usize> = grouped[&Cell::B]
            .keys()
            .map(|label| label.trim().parse().unwrap())
            .collect();
        assert_eq!(occupancies, [1, 16, 128, 256]);
    }

    #[test]
    fn writes_trie_charts() {
        use crate::bench_id::BenchId;
        use crate::bench_id::TrieArity;
        let ms = vec![Measurement::point(
            BenchId::Trie {
                arity: TrieArity::A16,
                op: "clone".to_owned(),
                store: "PackedStore".to_owned(),
                shape: "Bushy".to_owned(),
            },
            12.5,
        )];
        let dir = std::env::temp_dir().join("xtask-charts-trie-test");
        std::fs::create_dir_all(&dir).unwrap();
        let written = write_charts(&ms, &dir).expect("charts");
        let names: Vec<String> = written
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().any(|n| n == "trie-arity16-clone.svg"),
            "trie svg written"
        );
        let svg = std::fs::read_to_string(dir.join("trie-arity16-clone.svg")).unwrap();
        assert!(svg.contains("<svg"), "output is an SVG document");
        assert!(svg.contains("PackedStore"), "store label present");
    }
}
