use std::{fmt::Display, io::Write, path::Path};

use ab_glyph::{Font, FontRef, ScaleFont as _};
use image::{Rgb, RgbImage};
use imageproc::{drawing::draw_filled_rect_mut, rect::Rect};
use itertools::Itertools;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{
    error_context::Context,
    experiment::{ExperimentMetadata, Test},
    manager::Manager,
    open_pbt_format::Outcome,
    store::{Metric, Store},
};

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum MetricType {
    Discards,
    Tests,
    Shrinks,
    Time,
}

impl Display for MetricType {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            MetricType::Discards => write!(f, "discards"),
            MetricType::Tests => write!(f, "tests"),
            MetricType::Shrinks => write!(f, "shrinks"),
            MetricType::Time => write!(f, "time"),
        }
    }
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum AggregationType {
    Sum,
    Avg,
}

impl Display for AggregationType {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            AggregationType::Sum => write!(f, "sum"),
            AggregationType::Avg => write!(f, "avg"),
        }
    }
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum VisualizationType {
    Bucket,
    Bar,
    Line,
}

/// Quote a cell per RFC 4180 when it contains a comma, quote, or newline.
fn csv_field(value: &str) -> String {
    if value.contains(',') || value.contains('"') || value.contains('\n') {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

/// Writes metric cells in the same order as the header emitted by
/// `get_agg_metrics`: aggby fields, then discards, tests, shrinks, time, and
/// the group's solved and trial counts.
pub(crate) fn write_row<W: std::io::Write>(
    writer: &mut W,
    metric: &serde_json::Value,
    aggby: &[String],
) -> anyhow::Result<()> {
    let mut row = vec![];
    for a in aggby {
        let cell = metric.get(a).map_or(String::new(), |v| match v {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        });
        row.push(csv_field(&cell));
    }
    for (field, precision) in [("discards", 2), ("tests", 2), ("shrinks", 2), ("time", 4)] {
        row.push(metric.get(field).map_or("NaN".to_string(), |v| {
            v.as_f64()
                .map_or("NaN".to_string(), |t| format!("{:.*}", precision, t))
        }));
    }
    for field in ["solved", "trials"] {
        if let Some(n) = metric.get(field).and_then(serde_json::Value::as_u64) {
            row.push(n.to_string());
        }
    }

    tracing::debug!("Writing row: {:?}", row);
    writer
        .write_all(row.join(",").as_bytes())
        .context("Failed to write row")?;

    writer.write_all(b"\n").context("Failed to write newline")
}

/// An optional count field: absent contributes 0, but a value that is present
/// yet non-numeric is corruption and errors rather than silently counting 0.
fn count_field(m: &Metric, field: &str) -> anyhow::Result<f64> {
    match m.data.get(field) {
        None => Ok(0.0),
        Some(v) => v
            .as_f64()
            .with_context(|| format!("metric field '{field}' is not numeric: {m:?}")),
    }
}

/// Sum discards/tests/shrinks/time across a group of metrics. Absent count
/// fields contribute 0; any field that is present but malformed — a
/// non-numeric count, or a missing/unparseable time — is a clean error rather
/// than a silent 0 (counts) or a panic (time).
fn sum_metrics<'a>(
    metrics: impl IntoIterator<Item = &'a Metric>,
) -> anyhow::Result<(f64, f64, f64, f64)> {
    let mut acc = (0.0, 0.0, 0.0, 0.0);
    for m in metrics {
        acc.0 += count_field(m, "discards")?;
        acc.1 += count_field(m, "tests")?;
        acc.2 += count_field(m, "shrinks")?;
        let time = m
            .data
            .get("time")
            .and_then(serde_json::Value::as_str)
            .with_context(|| format!("metric has no string 'time' field: {m:?}"))?;
        acc.3 += crate::duration::parse(time)
            .with_context(|| format!("failed to parse time {time:?} for metric: {m:?}"))?
            .as_secs_f64();
    }
    Ok(acc)
}

/// How a group of trials becomes one number per field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum Stat {
    /// The mean over the group, which requires every trial to have finished
    /// (any timeout makes the group NaN). Comparisons stay apples to apples.
    #[default]
    All,
    /// The median over the group, reported whenever more than half the
    /// trials found the bug. Unfinished trials count as slower than every
    /// finished one, which makes the median exact despite the timeouts.
    Partial,
}

impl Display for Stat {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Stat::All => write!(f, "all"),
            Stat::Partial => write!(f, "partial"),
        }
    }
}

/// One group's aggregate: (discards, tests, shrinks, time in seconds), each
/// NaN when the statistic is undefined, and the counts behind it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct GroupSummary {
    pub(crate) values: (f64, f64, f64, f64),
    /// Trials that found the bug.
    pub(crate) solved: usize,
    pub(crate) trials: usize,
    pub(crate) aborted: usize,
}

fn outcome(m: &Metric) -> Outcome {
    Outcome::of(m.data.get("status").and_then(Value::as_str))
}

/// Whether a trial produced a measurement rather than a lower bound.
///
/// On a mutated program the measurement is the time to find the bug, so
/// only a trial that found it counts; one that finished without finding it
/// (`passed`, `gave_up`) is as censored as one that timed out. On the
/// unmutated program there is no bug to find, and a trial that finished in
/// time is the measurement (of the run itself).
fn is_solved(m: &Metric) -> bool {
    let mutated = m
        .data
        .get("mutations")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    match outcome(m) {
        Outcome::FoundBug => true,
        Outcome::TimedOut | Outcome::Aborted => false,
        Outcome::Other => !mutated,
    }
}

/// Aggregate one group of trial metrics with `stat`.
///
/// An aborted trial is a harness error, not a measurement, so it makes the
/// group NaN under either statistic.
///
/// `All` is the mean over the group, NaN unless every trial is solved (see
/// [`is_solved`]): a timeout, or on a mutated program a trial that finished
/// without finding the bug, would otherwise be averaged in as if it had.
///
/// `Partial` treats every unsolved trial as right-censored: its true
/// time-to-failure exceeds anything observed. Ranking those last, the
/// median is exact as long as more than half the trials are solved, because
/// the middle rank(s) then all fall on solved trials. With fewer, it is NaN.
pub(crate) fn summarize_group(group: &[&Metric], stat: Stat) -> anyhow::Result<GroupSummary> {
    let nan = (f64::NAN, f64::NAN, f64::NAN, f64::NAN);
    let trials = group.len();
    let aborted = group
        .iter()
        .filter(|m| outcome(m) == Outcome::Aborted)
        .count();
    let solved = group.iter().filter(|m| is_solved(m)).count();
    let summary = |values| GroupSummary {
        values,
        solved,
        trials,
        aborted,
    };

    if trials == 0 || aborted > 0 {
        return Ok(summary(nan));
    }

    match stat {
        Stat::All => {
            if solved < trials {
                return Ok(summary(nan));
            }
            let sums = sum_metrics(group.iter().copied())?;
            let n = trials as f64;
            Ok(summary((sums.0 / n, sums.1 / n, sums.2 / n, sums.3 / n)))
        }
        Stat::Partial => {
            if solved * 2 <= trials {
                return Ok(summary(nan));
            }
            let solved_metrics: Vec<&Metric> =
                group.iter().copied().filter(|m| is_solved(m)).collect();
            let mut fields: [Vec<f64>; 4] = Default::default();
            for m in &solved_metrics {
                let (d, t, s, time) = sum_metrics(std::iter::once(*m))?;
                for (column, v) in fields.iter_mut().zip([d, t, s, time]) {
                    column.push(v);
                }
            }
            let censored = trials - solved;
            let [d, t, s, time] = fields.map(|column| censored_median(column, censored));
            Ok(summary((d, t, s, time)))
        }
    }
}

/// Median of `observed` plus `censored` values known only to exceed all of
/// them. The caller guarantees `observed.len() > censored`, so the middle
/// rank(s) are observed values.
fn censored_median(mut observed: Vec<f64>, censored: usize) -> f64 {
    observed.sort_by(f64::total_cmp);
    let n = observed.len() + censored;
    if n % 2 == 1 {
        observed[n / 2]
    } else {
        (observed[n / 2 - 1] + observed[n / 2]) / 2.0
    }
}

#[allow(clippy::too_many_arguments)]
pub fn invoke(
    _mgr: Manager,
    experiment: ExperimentMetadata,
    figure_name: String,
    tests: Vec<String>,
    groupby: Vec<String>,
    aggby: Vec<String>,
    metric: MetricType,
    buckets: Vec<f64>,
    max: Option<f64>,
    typ_: VisualizationType,
    hatched: Vec<usize>,
    stat: Stat,
) -> anyhow::Result<()> {
    tracing::trace!("visualizing experiment with name '{:?}'", experiment.name);

    if tests.is_empty() {
        anyhow::bail!("No tests provided. Please specify at least one test to run.");
    }

    let mut store = Store::new(experiment.store.clone())
        .context("Failed to load the store for visualization")?;
    store.load_metrics()?;

    let agg_metrics = get_agg_metrics(&experiment, &store, &figure_name, &tests, &aggby, stat)?;

    tracing::trace!("Aggregated metrics: {:#?}", agg_metrics);

    tracing::debug!("Number of aggregated metrics: {}", agg_metrics.len());

    tracing::debug!("Groupby fields: {:#?}", groupby);

    match typ_ {
        VisualizationType::Bucket => draw_bucket_chart(
            &experiment,
            &figure_name,
            agg_metrics,
            groupby,
            metric,
            buckets,
            hatched,
        ),
        VisualizationType::Bar => {
            draw_bar_chart(
                &experiment,
                figure_name,
                agg_metrics,
                groupby,
                AggregationType::Sum, // Assuming sum for bar chart
                AggregationType::Avg, // Assuming avg for bar chart
                metric,
                max,
            )
        }
        VisualizationType::Line => {
            // Placeholder for line chart implementation
            anyhow::bail!("Line chart visualization is not implemented yet.");
        }
    }
}

fn get_agg_metrics(
    experiment: &ExperimentMetadata,
    store: &Store,
    figure_name: &str,
    tests: &[String],
    aggby: &[String],
    stat: Stat,
) -> anyhow::Result<Vec<serde_json::Map<std::string::String, serde_json::Value>>> {
    let figures_path = experiment.path.join("figures");

    let tests = tests
        .iter()
        .map(|test| {
            let test_path = experiment
                .path
                .join("tests")
                .join(test)
                .with_extension("json");
            let test: Vec<Test> =
                serde_json::from_str(&std::fs::read_to_string(&test_path).with_context(|| {
                    format!(
                        "Could not read test at {}, available tests are:\n{}",
                        test_path.display(),
                        std::fs::read_dir(experiment.path.join("tests"))
                            .unwrap()
                            .filter_map(|e| e.ok())
                            .map(|e| e.file_name().to_string_lossy().to_string())
                            .collect::<Vec<_>>()
                            .join("\n")
                    )
                })?)?;
            Result::<Vec<Test>, anyhow::Error>::Ok(test)
        })
        .collect::<Result<Vec<_>, _>>()?;

    let tests: Vec<Test> = tests.into_iter().flatten().collect();

    if tests.is_empty() {
        anyhow::bail!("No tests loaded for visualization");
    }

    tracing::trace!("Loaded {} tests for visualization", tests.len());

    let metrics = tests
        .iter()
        .flat_map(|test| {
            store.metrics.iter().filter_map(|m| {
                let workload = m.data.get("workload").and_then(serde_json::Value::as_str)?;
                let mutations = m
                    .data
                    .get("mutations")
                    .and_then(serde_json::Value::as_array)?;
                let strategy = m.data.get("strategy").and_then(serde_json::Value::as_str)?;
                let property = m.data.get("property").and_then(serde_json::Value::as_str)?;
                let mode = m.data.get("mode").and_then(serde_json::Value::as_str)?;

                // For Cross mode, the metric's workload = consumer's.
                let test_wl = match &test.mode {
                    crate::experiment::Mode::Cross { consumer, .. } => consumer.workload.as_str(),
                    _ => test.workload.as_str(),
                };

                let result = test_wl == workload
                    && &test.mutations == mutations
                    && test.tasks.iter().any(|task| {
                        task.get("strategy").and_then(serde_json::Value::as_str) == Some(strategy)
                            && task.get("property").and_then(serde_json::Value::as_str)
                                == Some(property)
                    })
                    && test.mode.name() == mode;

                if result {
                    Some(m)
                } else {
                    None
                }
            })
        })
        .collect::<Vec<_>>();

    if metrics.is_empty() {
        anyhow::bail!(
            "none of the {} metrics in the store matched the requested tests; \
             check that the store records carry the fields the filter matches on \
             (workload, strategy, property, mutations, mode)",
            store.metrics.len()
        );
    }

    let raw_data_path = figures_path.join(format!("{}_raw.csv", figure_name));
    let mut raw_data_file = std::fs::File::create(&raw_data_path).context(format!(
        "Failed to create raw data file at {}",
        raw_data_path.display()
    ))?;

    let mut top_row = aggby
        .iter()
        .map(|a| a.as_str())
        .chain(
            ["discards", "tests", "shrinks", "time", "solved", "trials"]
                .iter()
                .copied(),
        )
        .collect::<Vec<_>>()
        .join(",");
    top_row.push('\n');
    raw_data_file.write_all(top_row.as_bytes())?;

    tracing::debug!("Aggregated metrics by: {:#?}", aggby);

    tracing::trace!("metrics: {:#?}", &metrics[..]);

    require_fields(
        metrics.iter().map(|m| &m.data),
        aggby,
        "pass a different --aggby",
    )?;

    let aggs = aggby
        .iter()
        .map(|g| {
            metrics
                .iter()
                .filter_map(|m| m.data.get(g))
                .unique()
                .collect::<Vec<_>>()
        })
        .multi_cartesian_product()
        .collect::<Vec<Vec<_>>>();

    tracing::trace!("Aggregations: {:#?}", aggs);

    let agg_metrics = aggs
        .iter()
        .map(|agg| -> anyhow::Result<Option<Map<String, Value>>> {
            let agg_metrics = metrics
                .iter()
                .filter(|m| {
                    aggby.iter().enumerate().all(|(i, g)| {
                        tracing::trace!(
                            "Checking if metric {:?} has groupby field {}: {:?} == {:?}",
                            m.data,
                            g,
                            agg[i],
                            m.data.get(g)
                        );
                        m.data.get(g).is_some_and(|v| agg[i] == v)
                    })
                })
                .collect::<Vec<_>>();

            if agg_metrics.is_empty() {
                tracing::trace!("No metrics found for group: {:?}", agg);
                return Ok(None);
            }
            tracing::trace!("Group: {:#?}", agg);
            tracing::trace!("Number of metrics in agg: {}", agg_metrics.len());
            let group: Vec<&Metric> = agg_metrics.iter().map(|m| **m).collect();
            let summary = summarize_group(&group, stat)?;
            if summary.aborted > 0 {
                tracing::error!(
                    "{} of {} trials in group {:?} were aborted",
                    summary.aborted,
                    summary.trials,
                    agg
                );
            } else if summary.solved < summary.trials {
                tracing::warn!(
                    "{} of {} trials in group {:?} did not find the bug",
                    summary.trials - summary.solved,
                    summary.trials,
                    agg
                );
            }
            let avgs = summary.values;

            // Build the row dynamically from aggby — its ordering can vary
            // (default is workload/strategy/property/mutations/mode; not every
            // call specifies "cross" or "language") so a hard-coded index map
            // panics for any aggby shorter than 6 entries.
            let mut data = serde_json::Map::new();
            for (i, key) in aggby.iter().enumerate() {
                if let Some(v) = agg.get(i) {
                    data.insert(key.clone(), (*v).clone());
                }
            }
            data.insert("discards".to_string(), serde_json::Value::from(avgs.0));
            data.insert("tests".to_string(), serde_json::Value::from(avgs.1));
            data.insert("shrinks".to_string(), serde_json::Value::from(avgs.2));
            data.insert("time".to_string(), serde_json::Value::from(avgs.3));
            data.insert("solved".to_string(), summary.solved.into());
            data.insert("trials".to_string(), summary.trials.into());
            let data = serde_json::Value::Object(data);
            tracing::debug!("Writing to {}: {:#?}", raw_data_path.display(), data);
            let _ = write_row(&mut raw_data_file, &data, aggby);

            Ok(data.as_object().cloned())
        })
        .collect::<anyhow::Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();

    tracing::trace!("Aggregated metrics: {:#?}", agg_metrics);

    Ok(agg_metrics)
}

fn draw_bucket_chart(
    experiment: &ExperimentMetadata,
    figure_name: &str,
    agg_metrics: Vec<Map<String, Value>>,
    groupby: Vec<String>,
    metric: MetricType,
    mut buckets: Vec<f64>,
    hatched_indices: Vec<usize>,
) -> anyhow::Result<()> {
    require_fields(agg_metrics.iter(), &groupby, "add it to --aggby")?;
    let mut groups = groupby
        .iter()
        .map(|g| {
            agg_metrics
                .iter()
                .filter_map(|m| m.get(g))
                .unique()
                .collect::<Vec<_>>()
        })
        .multi_cartesian_product()
        .collect::<Vec<Vec<_>>>();

    // Remove empty groups, meaning groups that filter no metrics.
    groups.retain(|g| {
        agg_metrics.iter().any(|m| {
            groupby
                .iter()
                .enumerate()
                .all(|(i, g_)| m.get(g_).is_some_and(|v| g[i] == v))
        })
    });

    // The following code creates the sizes of the image;
    // Image width is fixed at 4000px.
    let width = 4000.0;
    // The ratio of the height is calculated based on the number of groups.
    let ratio = 0.2 + 0.1 * (groups.len() as f64);
    let height = (width * ratio).round();
    // The height of each bucket is calculated based on the number of groups.
    // The margins between the buckets are 10% of the bucket height.
    // For N groups, the height of the image is;
    // height  = N * bucket_height + (N+1) / 10 * bucket_height.
    // --> bucket_height = height / (N * 1.1 + 0.1).
    let bucket_height = height / (groups.len() as f64 * 1.1 + 0.1);
    // The margin between the buckets is 10% of the bucket height.
    let margin = bucket_height * 0.1;

    let mut image = RgbImage::new(width as u32, height as u32);

    draw_filled_rect_mut(
        &mut image,
        Rect::at(0, 0).of_size(width as u32, height as u32),
        Rgb([255, 255, 255]),
    );

    let colors = [
        Rgb([0x00, 0x00, 0x00]), // black
        Rgb([0x90, 0x0D, 0x0D]), // red
        Rgb([0xDC, 0x5F, 0x00]), // orange
        Rgb([0x24, 0x37, 0x63]), // blue
        Rgb([0x43, 0x6E, 0x4F]), // green
        Rgb([0x47, 0x09, 0x38]), // purple
        Rgb([0xD6, 0x1C, 0x4E]), // pink
        Rgb([0x33, 0x47, 0x56]), // dark blue
        Rgb([0x29, 0x00, 0x01]), // dark brown
        Rgb([0x00, 0x00, 0x00]), // black
    ];

    for (i, group) in groups.iter().enumerate() {
        tracing::trace!("Processing group {i}: {:?}", group);
        let group_metrics = agg_metrics
            .iter()
            .filter(|m| {
                groupby
                    .iter()
                    .enumerate()
                    .all(|(i, g)| m.get(g).is_some_and(|v| group[i] == v))
            })
            .collect::<Vec<_>>();

        if buckets[0] != 0.0 {
            buckets.insert(0, 0.0);
        }
        if buckets.last() != Some(&f64::INFINITY) {
            buckets.push(f64::INFINITY);
        }

        // create buckets between b[0-1], b[1-2], ..., b[n-1-n]
        #[allow(clippy::type_complexity)]
        let mut buckets: Vec<((f64, f64), Vec<Map<String, Value>>)> = buckets
            .windows(2)
            .map(|w| ((w[0], w[1]), vec![]))
            .collect::<Vec<_>>();

        for metric in &group_metrics {
            let time = metric
                .get("time")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(f64::MAX);

            for ((start, end), metrics) in &mut buckets {
                if time >= *start && time < *end {
                    metrics.push((*metric).clone());
                }
            }
        }

        tracing::trace!(
            "\n\tGroup: {:?}\n\tBuckets: {:?}",
            group,
            buckets
                .iter()
                .map(|((start, end), values)| format!(
                    "{:.2} - {:.2}: {:?}",
                    start,
                    end,
                    values
                        .iter()
                        .map(|m| m
                            .get(metric.to_string().as_str())
                            .and_then(serde_json::Value::as_f64)
                            .unwrap_or(0.0))
                        .collect::<Vec<_>>()
                ))
                .collect::<Vec<_>>()
        );

        for ((start, end), values) in &buckets {
            for m in values {
                tracing::debug!("Bucket ({:.2}, {:.2}) contains metric: {:?}", start, end, m);
            }
        }

        let buckets = buckets
            .into_iter()
            .map(|((start, end), values)| {
                (
                    (start, end),
                    values
                        .iter()
                        .map(|m| {
                            m.get(metric.to_string().as_str())
                                .and_then(serde_json::Value::as_f64)
                                .unwrap_or(0.0)
                        })
                        .collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>();

        let cfg = BucketDrawConfig {
            width,
            height,
            margin,
            bucket_height,
            bucket_index: i,
            fill_color: colors[i % colors.len()],
            legend: false,
            hatched: hatched_indices.contains(&i),
        };
        let group = group
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join(" - ");

        draw_buckets_line(&mut image, &group, buckets, cfg);
    }

    let name = format!("{}_{}.png", figure_name, metric);

    let path = experiment.path.join("figures").join(name);
    tracing::info!("Saving image to: {}", path.display());
    image.save(path).expect("Failed to save image");

    // Draw the legend

    let mut image = RgbImage::new(width as u32, height as u32);

    draw_filled_rect_mut(
        &mut image,
        Rect::at(0, 0).of_size(width as u32, height as u32),
        Rgb([255, 255, 255]),
    );

    for (i, group) in groups.iter().enumerate() {
        tracing::trace!("Processing group {i}: {:?}", group);
        if buckets[0] != 0.0 {
            buckets.insert(0, 0.0);
        }
        if buckets.last() != Some(&f64::INFINITY) {
            buckets.push(f64::INFINITY);
        }

        // create buckets between b[0-1], b[1-2], ..., b[n-1-n]
        let buckets: Vec<((f64, f64), Vec<f64>)> = buckets
            .windows(2)
            .map(|w| ((w[0], w[1]), vec![0.0]))
            .collect::<Vec<_>>();

        let cfg = BucketDrawConfig {
            width,
            height,
            margin,
            bucket_height,
            bucket_index: i,
            legend: true,
            fill_color: colors[i % colors.len()],
            hatched: hatched_indices.contains(&i),
        };
        let group = group
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join(" - ");

        draw_buckets_line(&mut image, &group, buckets, cfg);
    }

    let name = format!("{}_{}_legend.png", figure_name, metric);
    let path = experiment.path.join("figures").join(name);
    tracing::info!("Saving legend image to: {}", path.display());
    image.save(path).expect("Failed to save image");

    Ok(())
}

pub struct BucketDrawConfig {
    pub width: f64,
    pub height: f64,
    pub margin: f64,
    pub bucket_height: f64,
    pub bucket_index: usize,
    pub legend: bool,
    pub fill_color: Rgb<u8>,
    pub hatched: bool,
}

fn luma(r: u8, g: u8, b: u8) -> f64 {
    0.299 * r as f64 + 0.587 * g as f64 + 0.114 * b as f64
}

fn text_color(fill_color: Rgb<u8>) -> Rgb<u8> {
    // Use a simple heuristic to determine text color based on the fill color
    // If the fill color is light, use dark text; if dark, use light text
    let luma_value = luma(fill_color[0], fill_color[1], fill_color[2]);

    if luma_value > 100.0 {
        Rgb([0u8, 0u8, 0u8]) // Dark text for light background
    } else {
        Rgb([255u8, 255u8, 255u8]) // Light text for dark background
    }
}

fn rendered_text_width_and_height(text: &str, font: &FontRef, font_size: f64) -> (f64, f64) {
    let scaled_font = font.as_scaled(font_size as f32);
    let mut width = 0.0;

    for ch in text.chars() {
        let glyph = scaled_font.scaled_glyph(ch);
        width += scaled_font.h_advance(glyph.id);
    }

    let height = scaled_font.height() as f64;

    (width as f64, height)
}

/// Draw diagonal hatch lines over a rectangular region
#[allow(clippy::too_many_arguments)]
fn draw_hatch_lines(
    image: &mut RgbImage,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    line_color: Rgb<u8>,
    spacing: i32,
    line_width: i32,
) {
    // Draw diagonal lines from bottom-left to top-right
    let x_end = x + width as i32;
    let y_end = y + height as i32;

    // Start from the left side and bottom side
    let mut start_x = x - height as i32;
    while start_x < x_end {
        // Calculate line endpoints clipped to the rectangle
        let x1 = start_x.max(x);
        let y1 = (y_end - (x1 - start_x)).min(y_end).max(y);
        let x2 = (start_x + height as i32).min(x_end);
        let y2 = (y_end - (x2 - start_x)).min(y_end).max(y);

        // Draw the line with thickness
        for offset in 0..line_width {
            imageproc::drawing::draw_line_segment_mut(
                image,
                ((x1 + offset) as f32, y1 as f32),
                ((x2 + offset) as f32, y2 as f32),
                line_color,
            );
        }

        start_x += spacing;
    }
}

fn draw_buckets_line(
    image: &mut RgbImage,
    _group_label: &str,
    buckets: Vec<((f64, f64), Vec<f64>)>,
    mut cfg: BucketDrawConfig,
) {
    let total_num_bugs = buckets
        .iter()
        .map(|(_, metrics)| metrics.len())
        .sum::<usize>();

    let single_bug_width = (cfg.width - 2.0 * cfg.margin) / total_num_bugs as f64;

    let mut x = cfg.margin;
    let y = cfg.margin + cfg.bucket_index as f64 * (cfg.bucket_height + cfg.margin);

    let scale = if cfg.legend {
        cfg.bucket_height * 0.2
    } else {
        cfg.bucket_height * 0.4
    };

    // A single-bucket line has no gradient steps; clamp the divisor to 1 to
    // avoid dividing by zero, and saturate the 240-fill subtraction so a light
    // fill color can't underflow.
    let steps = buckets.len().saturating_sub(1).max(1) as u8;
    let color_moves = [
        240u8.saturating_sub(cfg.fill_color[0]) / steps,
        240u8.saturating_sub(cfg.fill_color[1]) / steps,
        240u8.saturating_sub(cfg.fill_color[2]) / steps,
    ];

    let font = ab_glyph::FontRef::try_from_slice(include_bytes!(
        "../../../assets/SourceCodePro-Medium.ttf"
    ))
    .expect("Failed to load font");

    // Draw the group label at the top of the line
    // let (text_width, text_height) = rendered_text_width_and_height(group_label, &font, scale);
    // let text_x = cfg.margin + (cfg.width - 2.0 * cfg.margin) / 2.0 - text_width / 2.0;
    // let text_y = y - text_height - cfg.margin;
    // tracing::trace!(
    //     "Drawing group label '{}' at ({}, {}) with color {:?}",
    //     group_label,
    //     text_x,
    //     text_y,
    //     text_color(cfg.fill_color)
    // );
    // imageproc::drawing::draw_text_mut(
    //     image,
    //     text_color(cfg.fill_color),
    //     text_x as i32,
    //     text_y as i32,
    //     scale as f32,
    //     &font,
    //     group_label,
    // );

    for ((begin, end), metrics) in buckets {
        if metrics.is_empty() {
            cfg.fill_color[0] = cfg.fill_color[0].saturating_add(color_moves[0]);
            cfg.fill_color[1] = cfg.fill_color[1].saturating_add(color_moves[1]);
            cfg.fill_color[2] = cfg.fill_color[2].saturating_add(color_moves[2]);

            continue; // Skip empty buckets
        }

        // Calculate the width of the bucket based on the number of metrics
        let bucket_width = metrics.len() as f64 * single_bug_width;

        // Calculate the text color based on the fill color
        let text_color = text_color(cfg.fill_color);

        tracing::trace!(
            "Filling rectangle from ({}, {}) to ({}, {}) with color {:?}",
            x,
            y,
            x + bucket_width,
            y + cfg.bucket_height,
            cfg.fill_color
        );

        let rect =
            Rect::at(x as i32, y as i32).of_size(bucket_width as u32, cfg.bucket_height as u32);

        draw_filled_rect_mut(image, rect, cfg.fill_color);

        // Draw hatch lines if enabled
        if cfg.hatched {
            let hatch_color = Rgb([255u8, 255u8, 255u8]); // White hatching
            let spacing = (cfg.bucket_height * 0.15).max(8.0) as i32;
            let line_width = (cfg.bucket_height * 0.04).max(2.0) as i32;
            draw_hatch_lines(
                image,
                x as i32,
                y as i32,
                bucket_width as u32,
                cfg.bucket_height as u32,
                hatch_color,
                spacing,
                line_width,
            );
        }

        // Write the bucket label
        let label = if cfg.legend {
            format!("{} - {}", begin, end)
        } else {
            format!("{}", metrics.len())
        };
        let (text_width, text_height) = rendered_text_width_and_height(&label, &font, scale);

        if text_width > bucket_width {
            tracing::trace!(
                "Text width ({}) exceeds bucket width ({}), not drawing text",
                text_width,
                bucket_width
            );
        } else {
            let text_x = x + (bucket_width / 2.0) - (text_width / 2.0);
            let text_y = y + (cfg.bucket_height / 2.0) - (text_height / 2.0);
            tracing::trace!(
                "Drawing text '{}' at ({}, {}) with color {:?}",
                label,
                text_x,
                text_y,
                text_color
            );

            // Draw solid background behind text for readability on hatched bars
            if cfg.hatched {
                let padding = scale * 0.2;
                let bg_x = text_x - padding;
                let bg_y = text_y - padding;
                let bg_width = text_width + 2.0 * padding;
                let bg_height = text_height + 2.0 * padding;

                draw_filled_rect_mut(
                    image,
                    Rect::at(bg_x as i32, bg_y as i32).of_size(bg_width as u32, bg_height as u32),
                    cfg.fill_color,
                );
            }

            imageproc::drawing::draw_text_mut(
                image,
                text_color,
                text_x as i32,
                text_y as i32,
                scale as f32,
                &font,
                &label,
            );
        }
        cfg.fill_color[0] = cfg.fill_color[0].saturating_add(color_moves[0]);
        cfg.fill_color[1] = cfg.fill_color[1].saturating_add(color_moves[1]);
        cfg.fill_color[2] = cfg.fill_color[2].saturating_add(color_moves[2]);

        x += bucket_width;
    }
}

/// Draw bar charts for the given data.
/// The bars will show the total of a metric, aggregated
#[allow(clippy::too_many_arguments)]
pub fn draw_bar_chart(
    experiment: &ExperimentMetadata,
    figure_name: String,
    agg_metrics: Vec<Map<String, Value>>,
    groupby: Vec<String>,
    _group: AggregationType,
    _agg: AggregationType,
    metric: MetricType,
    max: Option<f64>,
) -> anyhow::Result<()> {
    tracing::trace!("Drawing bar chart for experiment '{:?}'", experiment.name);

    require_fields(agg_metrics.iter(), &groupby, "add it to --aggby")?;
    let mut groups = groupby
        .iter()
        .map(|g| {
            agg_metrics
                .iter()
                .filter_map(|m| m.get(g))
                .unique()
                .collect::<Vec<_>>()
        })
        .multi_cartesian_product()
        .collect::<Vec<Vec<_>>>();

    // Remove empty groups, meaning groups that filter no metrics.
    groups.retain(|g| {
        agg_metrics.iter().any(|m| {
            groupby
                .iter()
                .enumerate()
                .all(|(i, g_)| m.get(g_).is_some_and(|v| g[i] == v))
        })
    });

    // The following code creates the sizes of the image;
    // Image width is fixed at 4000px.
    let height = 2000.0;
    // The ratio of the height is calculated based on the number of groups.
    let ratio = 1.0 * (0.99_f64.powi(groups.len() as i32));
    let width = (height / ratio).round();
    // The width of each bar is calculated based on the number of groups.
    // The margins between the bars are 10% of the bar width.
    // For N groups, the width of the image is;
    // width  = N * bar_width + 0.5 * bar_width.
    // --> bar_width = width / (N + 0.5).
    let bar_width = width / (groups.len() as f64 + 0.5);
    // The margin between the bars is 10% of the bar width.
    let hmargin = bar_width * 0.1;
    let vmargin = bar_width * 0.5;

    let mut image = RgbImage::new(width as u32, height as u32);

    draw_filled_rect_mut(
        &mut image,
        Rect::at(0, 0).of_size(width as u32, height as u32),
        Rgb([255, 255, 255]),
    );

    let colors = [
        Rgb([0x00, 0x00, 0x00]), // black
        Rgb([0x90, 0x0D, 0x0D]), // red
        Rgb([0xDC, 0x5F, 0x00]), // orange
        Rgb([0x24, 0x37, 0x63]), // blue
        Rgb([0x43, 0x6E, 0x4F]), // green
        Rgb([0x47, 0x09, 0x38]), // purple
        Rgb([0xD6, 0x1C, 0x4E]), // pink
        Rgb([0x33, 0x47, 0x56]), // dark blue
        Rgb([0x29, 0x00, 0x01]), // dark brown
        Rgb([0x00, 0x00, 0x00]), // black
    ];

    let max = if let Some(max_value) = max {
        tracing::trace!("Max value: {}", max_value);
        max_value
    } else {
        let mut max = 0.0;
        for group in groups.iter() {
            let group_metrics = agg_metrics
                .iter()
                .filter(|m| {
                    groupby
                        .iter()
                        .enumerate()
                        .all(|(i, g)| m.get(g).is_some_and(|v| group[i] == v))
                })
                .collect::<Vec<_>>();

            // get total of the metric for the group
            let total = group_metrics.iter().fold(0.0, |acc, m| {
                acc + m
                    .get(metric.to_string().as_str())
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(0.0)
            });

            if total > max {
                max = total;
            }
        }
        max
    };

    // Draw the vertical line at the left side of the image
    let line_color = Rgb([0x00, 0x00, 0x00]); // black
    let line_rect = Rect::at(vmargin as i32, 0).of_size(20, (height - hmargin) as u32);
    draw_filled_rect_mut(&mut image, line_rect, line_color);

    // Draw the horizontal line at the bottom of the image
    let horizontal_line_rect =
        Rect::at(vmargin as i32, (height - hmargin) as i32).of_size(width as u32, 20);
    draw_filled_rect_mut(&mut image, horizontal_line_rect, line_color);

    // Tick marks on the vertical line
    let tick_count = 10;
    // get the order of magnitude of the max value
    let order = max.log10().ceil();
    // find the closest 10th value to the max
    let closest_tenth = (max / 10f64.powf(order - 1.0)).ceil() * 10f64.powf(order - 1.0);
    let tick_step = closest_tenth / tick_count as f64;
    tracing::trace!(
        "Max value: {}, Order: {}, Closest tenth: {}, Tick step: {}",
        max,
        order,
        closest_tenth,
        tick_step
    );
    // Draw tick marks and labels on the vertical line
    for i in 0..=tick_count {
        tracing::trace!(
            "Drawing tick mark for value {} at index {}",
            i as f64 * tick_step,
            i
        );
        let tick_value = i as f64 * tick_step;
        let tick_y = height - hmargin - (tick_value / max) * (height - 2.0 * vmargin);
        tracing::trace!(
            "Tick value: {}, Tick X:{}, Tick Y: {}",
            tick_value,
            (vmargin * 0.75) as i32,
            tick_y
        );
        let tick_rect =
            Rect::at((vmargin * 0.75) as i32, tick_y as i32).of_size((vmargin * 0.25) as u32, 20);
        draw_filled_rect_mut(&mut image, tick_rect, line_color);
        // Draw the tick label
        let label = format!("{:.2}", tick_value);
        let font = ab_glyph::FontRef::try_from_slice(include_bytes!(
            "../../../assets/SourceCodePro-Medium.ttf"
        ))
        .expect("Failed to load font");
        let scale = bar_width * 0.15;
        let (text_width, text_height) = rendered_text_width_and_height(&label, &font, scale);
        let text_x = vmargin * 0.75 - text_width - 5.0; // 5px padding
        let text_y = tick_y - text_height / 3.0; // Center the text vertically
        tracing::trace!(
            "Drawing tick label '{}' at ({}, {}) with color {:?}",
            label,
            text_x,
            text_y,
            line_color
        );
        imageproc::drawing::draw_text_mut(
            &mut image,
            line_color,
            text_x as i32,
            text_y as i32,
            scale as f32,
            &font,
            &label,
        );
    }

    for (i, group) in groups.iter().enumerate() {
        tracing::trace!("Processing group {i}: {:?}", group);
        let group_metrics = agg_metrics
            .iter()
            .filter(|m| {
                groupby
                    .iter()
                    .enumerate()
                    .all(|(i, g)| m.get(g).is_some_and(|v| group[i] == v))
            })
            .collect::<Vec<_>>();

        // get total of the metric for the group
        let total = group_metrics.iter().fold(0.0, |acc, m| {
            acc + m
                .get(metric.to_string().as_str())
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0)
        });

        tracing::trace!("Total for group {i}: {}", total);
        if total == 0.0 {
            tracing::warn!("Total for group {i} is 0, skipping");
            continue; // Skip groups with no data
        }
        // let bar_width = (width - 2.0 * hmargin) / groups.len() as f64;
        let bar_height = (total / max) * (height - 2.0 * hmargin);
        let x = vmargin + i as f64 * bar_width;
        let y = height - hmargin - bar_height;
        tracing::debug!(
            "Drawing bar for group {i} at ({}, {}) with size ({}, {}) and color {:?}",
            x,
            y,
            bar_width,
            bar_height,
            colors[i % colors.len()]
        );
        if bar_height < 1.0 {
            tracing::warn!(
                "Bar height for group {i} is less than 1px, skipping drawing to avoid artifacts"
            );
            continue; // Skip drawing bars that are too small
        }
        let rect = Rect::at(x as i32, y as i32).of_size(bar_width as u32, bar_height as u32);
        tracing::debug!(
            "Drawing rectangle for group {i} at ({}, {}) with size ({}, {}) and color {:?}",
            x,
            y,
            bar_width,
            bar_height,
            colors[i % colors.len()]
        );
        draw_filled_rect_mut(&mut image, rect, colors[i % colors.len()]);
    }

    let name = format!("{}_{}.png", figure_name, metric);

    let path = experiment.path.join("figures").join(name);
    tracing::info!("Saving image to: {}", path.display());
    image.save(path).expect("Failed to save image");

    Ok(())
}

/// JSON format for pre-computed bucket chart data
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BucketChartJson {
    pub num_buckets: usize,
    pub chart_names: Vec<String>,
    pub chart_colors: Vec<String>,
    pub bar_styles: Vec<String>,
    pub bucket_values: Vec<Vec<String>>,
}

/// Parse a hex color string (e.g., "#6d0e56") to Rgb<u8>
/// Parse a `#rrggbb` or `#rgb` hex color, falling back to black for any
/// channel that is missing or non-hex. Never panics: chart colors come from an
/// external `visualize-json` file, so a short or malformed string must not slice
/// out of bounds.
fn parse_hex_color(hex: &str) -> Rgb<u8> {
    let hex = hex.trim_start_matches('#');
    let channel = |s: Option<&str>| s.and_then(|s| u8::from_str_radix(s, 16).ok()).unwrap_or(0);
    match hex.len() {
        6 => Rgb([
            channel(hex.get(0..2)),
            channel(hex.get(2..4)),
            channel(hex.get(4..6)),
        ]),
        // #rgb shorthand: each digit is doubled (f -> ff)
        3 if hex.is_ascii() => {
            let dup = |i: usize| channel(hex.get(i..i + 1).map(|c| c.repeat(2)).as_deref());
            Rgb([dup(0), dup(1), dup(2)])
        }
        _ => Rgb([0, 0, 0]),
    }
}

/// Draw a bucket chart from a pre-computed JSON file
pub fn draw_bucket_chart_from_json(input_path: &Path, output_path: &Path) -> anyhow::Result<()> {
    // Read and parse JSON file
    let json_content = std::fs::read_to_string(input_path)
        .with_context(|| format!("Failed to read JSON file at {}", input_path.display()))?;
    let chart_data: BucketChartJson = serde_json::from_str(&json_content)
        .with_context(|| format!("Failed to parse JSON file at {}", input_path.display()))?;

    let num_rows = chart_data.bucket_values.len();

    // Calculate image dimensions based on number of rows
    let width = 4000.0;
    let ratio = 0.2 + 0.1 * (num_rows as f64);
    let height = (width * ratio).round();
    let bucket_height = height / (num_rows as f64 * 1.1 + 0.1);
    let margin = bucket_height * 0.1;

    let mut image = RgbImage::new(width as u32, height as u32);

    // Fill with white background
    draw_filled_rect_mut(
        &mut image,
        Rect::at(0, 0).of_size(width as u32, height as u32),
        Rgb([255, 255, 255]),
    );

    // Draw each row
    for (i, bucket_values) in chart_data.bucket_values.iter().enumerate() {
        // Parse the color for this row
        let base_color = if i < chart_data.chart_colors.len() {
            parse_hex_color(&chart_data.chart_colors[i])
        } else {
            Rgb([0x00, 0x00, 0x00]) // Default to black
        };

        // Check if this row should be hatched
        let hatched = if i < chart_data.bar_styles.len() {
            chart_data.bar_styles[i] == "hatched"
        } else {
            false
        };

        // Convert bucket values to the format expected by draw_buckets_line
        // Each bucket count becomes a vec with that many dummy elements
        let buckets: Vec<((f64, f64), Vec<f64>)> = bucket_values
            .iter()
            .enumerate()
            .map(|(bucket_idx, count_str)| {
                let count: usize = count_str.parse().unwrap_or(0);
                // Create dummy bucket bounds
                let start = bucket_idx as f64;
                let end = (bucket_idx + 1) as f64;
                // Create a vec with `count` elements (the actual values don't matter,
                // only the length is used for bucket width calculation)
                ((start, end), vec![1.0; count])
            })
            .collect();

        let cfg = BucketDrawConfig {
            width,
            height,
            margin,
            bucket_height,
            bucket_index: i,
            fill_color: base_color,
            legend: false,
            hatched,
        };

        let label = if i < chart_data.chart_names.len() {
            &chart_data.chart_names[i]
        } else {
            ""
        };

        draw_buckets_line(&mut image, label, buckets, cfg);
    }

    // Save the image
    tracing::info!("Saving image to: {}", output_path.display());
    image
        .save(output_path)
        .with_context(|| format!("Failed to save image to {}", output_path.display()))?;

    Ok(())
}

/// Every row must have every grouping field; a missing one used to panic
/// mid-chart. `hint` says how to fix the command line.
fn require_fields<'a>(
    mut rows: impl Iterator<Item = &'a Map<String, Value>>,
    fields: &[String],
    hint: &str,
) -> anyhow::Result<()> {
    if let Some((row, f)) = rows.find_map(|row| {
        fields
            .iter()
            .find(|f| !row.contains_key(*f))
            .map(|f| (row, f))
    }) {
        anyhow::bail!("A row has no '{f}' field ({hint}): {row:?}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metric(discards: f64, tests: f64, shrinks: f64, time: &str) -> Metric {
        let mut data = serde_json::Map::new();
        data.insert("discards".into(), discards.into());
        data.insert("tests".into(), tests.into());
        data.insert("shrinks".into(), shrinks.into());
        data.insert("time".into(), time.into());
        Metric {
            data,
            hash: "test".into(),
        }
    }

    /// A trial on a mutated program.
    fn trial(status: &str, time: &str, tests: f64) -> Metric {
        let mut m = metric(0.0, tests, 0.0, time);
        m.data.insert("status".into(), status.into());
        m.data.insert("timeout".into(), 60.0.into());
        m.data
            .insert("mutations".into(), serde_json::json!(["m_1"]));
        m
    }

    /// Regression: on a mutated program, a trial that finished without
    /// finding the bug (`passed`) was averaged in as if it had found it.
    #[test]
    fn all_is_nan_when_a_mutant_trial_missed_the_bug() {
        let group = [trial("found_bug", "1s", 10.0), trial("passed", "5s", 500.0)];
        let s = summarize(&group, Stat::All);
        assert!(s.values.3.is_nan(), "{s:?}");
        assert_eq!((s.solved, s.trials), (1, 2));
    }

    /// On the unmutated program there is no bug to find: finished trials are
    /// the measurement.
    #[test]
    fn unmutated_runs_that_finish_are_measurements() {
        let mut a = trial("passed", "1s", 10.0);
        let mut b = trial("passed", "3s", 30.0);
        for m in [&mut a, &mut b] {
            m.data.insert("mutations".into(), serde_json::json!([]));
        }
        let s = summarize(&[a, b], Stat::All);
        assert_eq!(s.values.3, 2.0);
        assert_eq!((s.solved, s.trials), (2, 2));
    }

    fn summarize(trials: &[Metric], stat: Stat) -> GroupSummary {
        let group: Vec<&Metric> = trials.iter().collect();
        summarize_group(&group, stat).unwrap()
    }

    #[test]
    fn all_is_the_mean_and_needs_every_trial() {
        let solved = [
            trial("found_bug", "1s", 10.0),
            trial("found_bug", "3s", 30.0),
        ];
        let s = summarize(&solved, Stat::All);
        assert_eq!(s.values, (0.0, 20.0, 0.0, 2.0));
        assert_eq!((s.solved, s.trials), (2, 2));

        let one_timeout = [
            trial("found_bug", "1s", 10.0),
            trial("timed_out", "60s", 99.0),
        ];
        assert!(summarize(&one_timeout, Stat::All).values.3.is_nan());
    }

    /// Unsolved trials rank after every solved one, so with a majority solved
    /// the median is exact.
    #[test]
    fn partial_is_the_censored_median_with_a_majority_solved() {
        let group = [
            trial("found_bug", "4s", 40.0),
            trial("failed", "1s", 10.0),
            trial("timed_out", "60s", 999.0),
            trial("found_bug", "2s", 20.0),
            trial("passed", "5s", 500.0),
        ];
        // Ranks: 1s, 2s, 4s, >, > -> median is the 3rd, 4s.
        let s = summarize(&group, Stat::Partial);
        assert_eq!(s.values.3, 4.0);
        assert_eq!(s.values.1, 40.0);
        assert_eq!((s.solved, s.trials), (3, 5));

        // Even count: 4 trials, 3 solved -> mean of ranks 2 and 3.
        let even = [
            trial("found_bug", "1s", 0.0),
            trial("found_bug", "2s", 0.0),
            trial("found_bug", "6s", 0.0),
            trial("timed_out", "60s", 0.0),
        ];
        assert_eq!(summarize(&even, Stat::Partial).values.3, 4.0);
    }

    #[test]
    fn partial_is_nan_without_a_strict_majority() {
        let half = [
            trial("found_bug", "1s", 0.0),
            trial("timed_out", "60s", 0.0),
        ];
        let s = summarize(&half, Stat::Partial);
        assert!(s.values.3.is_nan());
        assert_eq!((s.solved, s.trials), (1, 2));
    }

    #[test]
    fn an_aborted_trial_makes_the_group_nan_either_way() {
        let group = [
            trial("found_bug", "1s", 0.0),
            trial("found_bug", "1s", 0.0),
            trial("aborted", "0s", 0.0),
        ];
        for stat in [Stat::All, Stat::Partial] {
            let s = summarize(&group, stat);
            assert!(s.values.3.is_nan(), "{stat}");
            assert_eq!(s.aborted, 1);
        }
    }

    /// Regression: discards was assigned (`=`) instead of accumulated (`+=`),
    /// so groups reported only the last record's discards.
    #[test]
    fn sum_metrics_sums_every_record() {
        let metrics = [
            metric(10.0, 1.0, 5.0, "1s"),
            metric(20.0, 2.0, 0.0, "2s"),
            metric(30.0, 3.0, 0.0, "500ms"),
        ];
        assert_eq!(sum_metrics(metrics.iter()).unwrap(), (60.0, 6.0, 5.0, 3.5));
    }

    /// A present-but-malformed field is a clean error, not a panic (time) or a
    /// silent 0 (counts). An absent count still contributes 0.
    #[test]
    fn sum_metrics_errors_on_malformed_fields() {
        let mut bad_time = metric(1.0, 1.0, 0.0, "1s");
        bad_time.data.insert("time".into(), "not-a-duration".into());
        assert!(sum_metrics([&bad_time]).is_err());

        let mut bad_count = metric(1.0, 1.0, 0.0, "1s");
        bad_count.data.insert("tests".into(), "N/A".into());
        assert!(sum_metrics([&bad_count]).is_err());

        let mut no_shrinks = metric(1.0, 1.0, 0.0, "1s");
        no_shrinks.data.remove("shrinks");
        assert_eq!(sum_metrics([&no_shrinks]).unwrap(), (1.0, 1.0, 0.0, 1.0));
    }

    /// Regression: rows were written tests-first while the header says
    /// discards-first, swapping the two columns in every raw CSV.
    #[test]
    fn write_row_matches_header_order() {
        let mut m = metric(1.0, 2.0, 3.0, "4s");
        m.data.insert("workload".into(), "bst".into());
        m.data.insert("time".into(), 4.0.into());
        let mut out = Vec::new();
        write_row(
            &mut out,
            &serde_json::Value::Object(m.data),
            &["workload".to_string()],
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "bst,1.00,2.00,3.00,4.0000\n"
        );
    }

    /// Regression: cells were joined with no escaping, so a mutations array
    /// (or any comma-containing value) shifted every downstream column.
    #[test]
    fn write_row_escapes_commas_in_cells() {
        let mut m = metric(1.0, 2.0, 3.0, "4s");
        m.data.insert("time".into(), 4.0.into());
        m.data
            .insert("mutations".into(), serde_json::json!(["a", "b"]));
        let mut out = Vec::new();
        write_row(
            &mut out,
            &serde_json::Value::Object(m.data),
            &["mutations".to_string()],
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\"[\"\"a\"\",\"\"b\"\"]\",1.00,2.00,3.00,4.0000\n"
        );
    }

    /// Regression: byte-slicing panicked on short or non-ASCII hex strings
    /// coming from an external visualize-json file.
    #[test]
    fn parse_hex_color_never_panics_on_bad_input() {
        assert_eq!(parse_hex_color("#3366ff"), Rgb([0x33, 0x66, 0xff]));
        assert_eq!(parse_hex_color("336699"), Rgb([0x33, 0x66, 0x99]));
        assert_eq!(parse_hex_color("#f0a"), Rgb([0xff, 0x00, 0xaa]));
        assert_eq!(parse_hex_color("#fff"), Rgb([0xff, 0xff, 0xff]));
        // malformed inputs fall back to black instead of panicking
        assert_eq!(parse_hex_color("#12"), Rgb([0, 0, 0]));
        assert_eq!(parse_hex_color(""), Rgb([0, 0, 0]));
        assert_eq!(parse_hex_color("#zzzzzz"), Rgb([0, 0, 0]));
        assert_eq!(parse_hex_color("€€€"), Rgb([0, 0, 0]));
    }

    #[test]
    fn csv_field_escapes_special_characters() {
        assert_eq!(csv_field("plain"), "plain");
        assert_eq!(csv_field("a,b"), "\"a,b\"");
        assert_eq!(csv_field("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_field("two\nlines"), "\"two\nlines\"");
    }
}
