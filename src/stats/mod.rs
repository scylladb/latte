use chrono::{DateTime, Local};
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::ops::Mul;
use std::time::{Duration, Instant, SystemTime};

use crate::exec::workload::WorkloadStats;
use crate::stats::latency::{LatencyDistribution, LatencyDistributionRecorder};
use crate::stats::value::{ValueDistribution, ValueDistributionRecorder};
use cpu_time::ProcessTime;
use hdrhistogram::serialization::interval_log;
use percentiles::Percentile;
use serde::{Deserialize, Serialize};
use throughput::ThroughputMeter;
use timeseries::TimeSeriesStats;

use crate::stats::histogram::HistogramWriter;

pub mod histogram;
pub mod latency;
pub mod percentiles;
pub mod session;
pub mod signed_histogram;
pub mod throughput;
pub mod timeseries;
pub mod value;

/// Computes the natural logarithm of the gamma function using the Lanczos approximation.
/// See: https://en.wikipedia.org/wiki/Lanczos_approximation
/// Coefficients from Numerical Recipes, 3rd edition, Section 6.1.
fn ln_gamma(x: f64) -> f64 {
    // Lanczos approximation coefficients (g=7, n=9)
    #[allow(clippy::excessive_precision)]
    const COEFFICIENTS: [f64; 9] = [
        0.99999999999980993,
        676.5203681218851,
        -1259.1392167224028,
        771.32342877765313,
        -176.61502916214059,
        12.507343278686905,
        -0.13857109526572012,
        9.9843695780195716e-6,
        1.5056327351493116e-7,
    ];
    if x < 0.5 {
        // Reflection formula: Γ(x)·Γ(1-x) = π/sin(πx)
        std::f64::consts::PI.ln() - (std::f64::consts::PI * x).sin().ln() - ln_gamma(1.0 - x)
    } else {
        let y = x - 1.0;
        let s = COEFFICIENTS[1..]
            .iter()
            .enumerate()
            .fold(COEFFICIENTS[0], |acc, (i, &c)| {
                acc + c / (y + i as f64 + 1.0)
            });
        let t = y + 7.5; // y + g + 0.5
        0.5 * (2.0 * std::f64::consts::PI).ln() + (y + 0.5) * t.ln() - t + s.ln()
    }
}

/// Computes the regularized incomplete beta function I_x(a, b)
/// using the continued fraction representation (Lentz's algorithm).
/// See: https://en.wikipedia.org/wiki/Beta_function#Incomplete_beta_function
/// Algorithm from Numerical Recipes, 3rd edition, Section 6.4 ("betacf").
fn regularized_incomplete_beta(x: f64, a: f64, b: f64) -> f64 {
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    // For better convergence, use the symmetry relation when x > (a+1)/(a+b+2)
    if x > (a + 1.0) / (a + b + 2.0) {
        return 1.0 - regularized_incomplete_beta(1.0 - x, b, a);
    }

    let ln_prefix =
        a * x.ln() + b * (1.0 - x).ln() - a.ln() - (ln_gamma(a) + ln_gamma(b) - ln_gamma(a + b));
    let prefix = ln_prefix.exp();

    // Evaluate the continued fraction using the modified Lentz's method
    const MAX_ITER: usize = 200;
    const EPSILON: f64 = 1e-14;
    const TINY: f64 = 1e-30;

    let mut c = 1.0;
    let mut d = 1.0 - (a + b) * x / (a + 1.0);
    if d.abs() < TINY {
        d = TINY;
    }
    d = 1.0 / d;
    let mut result = d;

    for m in 1..=MAX_ITER {
        let m = m as f64;
        // Even step: d_{2m}
        let numerator = m * (b - m) * x / ((a + 2.0 * m - 1.0) * (a + 2.0 * m));
        d = 1.0 + numerator * d;
        if d.abs() < TINY {
            d = TINY;
        }
        c = 1.0 + numerator / c;
        if c.abs() < TINY {
            c = TINY;
        }
        d = 1.0 / d;
        result *= d * c;

        // Odd step: d_{2m+1}
        let numerator = -(a + m) * (a + b + m) * x / ((a + 2.0 * m) * (a + 2.0 * m + 1.0));
        d = 1.0 + numerator * d;
        if d.abs() < TINY {
            d = TINY;
        }
        c = 1.0 + numerator / c;
        if c.abs() < TINY {
            c = TINY;
        }
        d = 1.0 / d;
        let delta = d * c;
        result *= delta;

        if (delta - 1.0).abs() < EPSILON {
            break;
        }
    }

    prefix * result
}

/// Computes the CDF of the Student's t-distribution with `df` degrees of freedom.
/// Uses the relationship: CDF(t, ν) = 1 - ½·I_x(ν/2, ½) where x = ν/(ν+t²).
/// See: https://en.wikipedia.org/wiki/Student%27s_t-distribution#Cumulative_distribution_function
fn students_t_cdf(t: f64, df: f64) -> f64 {
    if df <= 0.0 || df.is_nan() || t.is_nan() {
        return f64::NAN;
    }
    let x = df / (df + t * t);
    0.5 * (1.0 + (1.0 - regularized_incomplete_beta(x, df / 2.0, 0.5)).copysign(t))
}

/// Holds a mean and its error together.
/// Makes it more convenient to compare means, and it also reduces the number
/// of fields, because we don't have to keep the values and the errors in separate fields.
#[derive(Debug, Copy, Clone, Serialize, Deserialize)]
pub struct Mean {
    pub n: u64,
    pub value: f64,
    pub std_err: Option<f64>,
}

impl Mul<f64> for Mean {
    type Output = Mean;

    fn mul(self, rhs: f64) -> Self::Output {
        Mean {
            n: self.n,
            value: self.value * rhs,
            std_err: self.std_err.map(|e| e * rhs),
        }
    }
}

/// Returns the probability that the difference between two means is due to a chance.
/// Uses Welch's t-test allowing samples to have different variances.
/// See https://en.wikipedia.org/wiki/Welch%27s_t-test.
///
/// If any of the means is given without the error, or if the number of observations is too low,
/// returns 1.0.
///
/// Assumes data are i.i.d and distributed normally, but it can be used
/// for autocorrelated data as well, if the errors are properly corrected for autocorrelation
/// using Wilk's method. This is what `Mean` struct is doing automatically
/// when constructed from a vector.
pub fn t_test(mean1: &Mean, mean2: &Mean) -> f64 {
    if mean1.std_err.is_none() || mean2.std_err.is_none() {
        return 1.0;
    }
    let n1 = mean1.n as f64;
    let n2 = mean2.n as f64;
    let e1 = mean1.std_err.unwrap();
    let e2 = mean2.std_err.unwrap();
    let m1 = mean1.value;
    let m2 = mean2.value;
    let e1_sq = e1 * e1;
    let e2_sq = e2 * e2;
    let se_sq = e1_sq + e2_sq;
    let se = se_sq.sqrt();
    let t = (m1 - m2) / se;
    let freedom = se_sq * se_sq / (e1_sq * e1_sq / (n1 - 1.0) + e2_sq * e2_sq / (n2 - 1.0));
    if freedom > 0.0 && freedom.is_finite() {
        2.0 * (1.0 - students_t_cdf(t.abs(), freedom))
    } else {
        1.0
    }
}

/// Converts NaN to None.
fn not_nan(x: f64) -> Option<f64> {
    if x.is_nan() {
        None
    } else {
        Some(x)
    }
}

/// Converts NaN to None.
fn not_nan_f32(x: f32) -> Option<f32> {
    if x.is_nan() {
        None
    } else {
        Some(x)
    }
}

const MAX_KEPT_ERRORS: usize = 10;

/// Records basic statistics for a sample (a group) of requests
#[derive(Serialize, Deserialize, Debug)]
pub struct Sample {
    pub time_s: f32,
    pub duration_s: f32,
    pub cycle_count: u64,
    pub cycle_error_count: u64,
    pub request_count: u64,
    pub req_retry_errors: HashSet<String>,
    pub req_retry_count: u64,
    pub req_errors: HashSet<String>,
    pub req_error_count: u64,
    pub row_count: u64,
    pub mean_queue_len: f32,
    pub cycle_throughput: f32,
    pub req_throughput: f32,
    pub row_throughput: f32,

    pub cycle_latency: LatencyDistribution,
    pub cycle_latency_by_fn: HashMap<String, LatencyDistribution>,
    pub request_latency: LatencyDistribution,
    #[serde(default)]
    pub custom_metrics: HashMap<String, ValueDistribution>,
}

impl Sample {
    pub fn new(base_start_time: Instant, stats: &[WorkloadStats]) -> Sample {
        assert!(!stats.is_empty());

        let mut cycle_count = 0;
        let mut cycle_error_count = 0;
        let mut request_count = 0;
        let mut req_retry_errors = HashSet::new();
        let mut req_retry_count = 0;
        let mut row_count = 0;
        let mut errors = HashSet::new();
        let mut req_error_count = 0;
        let mut mean_queue_len = 0.0;
        let mut duration_s = 0.0;

        let mut request_latency = LatencyDistributionRecorder::default();
        let mut cycle_latency = LatencyDistributionRecorder::default();
        let mut cycle_latency_per_fn = HashMap::<String, LatencyDistributionRecorder>::new();
        let mut custom_metrics = HashMap::<String, ValueDistributionRecorder>::new();

        for s in stats {
            let ss = &s.session_stats;
            request_count += ss.req_count;
            row_count += ss.row_count;
            for (name, recorder) in &ss.custom_metrics {
                custom_metrics
                    .entry(name.clone())
                    .or_default()
                    .add(recorder);
            }
            if errors.len() < MAX_KEPT_ERRORS {
                errors.extend(ss.req_errors.iter().cloned());
            }
            req_retry_errors.extend(ss.req_retry_errors.iter().cloned());
            req_error_count += ss.req_error_count;
            req_retry_count += ss.req_retry_count;
            mean_queue_len += ss.mean_queue_length / stats.len() as f32;
            duration_s += (s.end_time - s.start_time).as_secs_f32() / stats.len() as f32;
            request_latency.add(&ss.resp_times_ns);

            for fs in &s.function_stats {
                cycle_count += fs.call_count;
                cycle_error_count += fs.error_count;
                cycle_latency.add(&fs.call_latency);
                cycle_latency_per_fn
                    .entry(fs.function.name.clone())
                    .or_default()
                    .add(&fs.call_latency);
            }
        }

        Sample {
            time_s: (stats[0].start_time - base_start_time).as_secs_f32(),
            duration_s,
            cycle_count,
            cycle_error_count,
            request_count,
            req_retry_errors,
            req_retry_count,
            req_errors: errors,
            req_error_count,
            row_count,
            mean_queue_len: not_nan_f32(mean_queue_len).unwrap_or(0.0),

            cycle_throughput: cycle_count as f32 / duration_s,
            req_throughput: request_count as f32 / duration_s,
            row_throughput: row_count as f32 / duration_s,

            cycle_latency: cycle_latency.distribution(),
            cycle_latency_by_fn: cycle_latency_per_fn
                .into_iter()
                .map(|(k, v)| (k, v.distribution()))
                .collect(),

            request_latency: request_latency.distribution(),

            custom_metrics: custom_metrics
                .into_iter()
                .map(|(k, v)| (k, v.distribution()))
                .collect(),
        }
    }
}

/// Stores the final statistics of the test run.
#[derive(Serialize, Deserialize, Debug)]
pub struct BenchmarkStats {
    pub start_time: DateTime<Local>,
    pub end_time: DateTime<Local>,
    pub elapsed_time_s: f64,
    pub cpu_time_s: f64,
    pub cpu_util: f64,
    pub cycle_count: u64,
    pub request_count: u64,
    pub requests_per_cycle: f64,
    pub request_retry_count: u64,
    pub request_retry_per_request: Option<f64>,
    pub errors: Vec<String>,
    pub error_count: u64,
    pub errors_ratio: Option<f64>,
    pub row_count: u64,
    pub row_count_per_req: Option<f64>,
    pub cycle_throughput: Mean,
    pub cycle_throughput_ratio: Option<f64>,
    pub req_throughput: Mean,
    pub row_throughput: Mean,
    pub cycle_latency: LatencyDistribution,
    pub cycle_latency_by_fn: HashMap<String, LatencyDistribution>,
    pub request_latency: Option<LatencyDistribution>,
    #[serde(default)]
    pub custom_metrics: HashMap<String, CustomMetric>,
    pub concurrency: Mean,
    pub concurrency_ratio: f64,
    #[serde(default)]
    pub run_metadata: HashMap<String, String>,
    pub log: Vec<Sample>,
}

/// A workload-defined metric: the distribution of its recorded values
/// together with the orientation declared by the workload script
/// (1 = higher is better, -1 = lower is better, 0 = undeclared).
#[derive(Serialize, Deserialize, Debug)]
pub struct CustomMetric {
    pub distribution: ValueDistribution,
    #[serde(default)]
    pub orientation: i8,
}

/// Stores the statistics of one or two test runs.
/// If the second run is given, enables comparisons between the runs.
pub struct BenchmarkCmp<'a> {
    pub v1: &'a BenchmarkStats,
    pub v2: Option<&'a BenchmarkStats>,
}

/// Significance level denoting strength of hypothesis.
/// The wrapped value denotes the probability of observing given outcome assuming
/// null-hypothesis is true (see: https://en.wikipedia.org/wiki/P-value).
#[derive(Clone, Copy)]
pub struct Significance(pub f64);

impl BenchmarkCmp<'_> {
    /// Compares samples collected in both runs for statistically significant difference.
    /// `f` a function applied to each sample
    fn cmp<F>(&self, f: F) -> Option<Significance>
    where
        F: Fn(&BenchmarkStats) -> Option<Mean> + Copy,
    {
        self.v2.and_then(|v2| {
            let m1 = f(self.v1);
            let m2 = f(v2);
            m1.and_then(|m1| m2.map(|m2| Significance(t_test(&m1, &m2))))
        })
    }

    /// Checks if call throughput means of two benchmark runs are significantly different.
    /// Returns None if the second benchmark is unset.
    pub fn cmp_cycle_throughput(&self) -> Option<Significance> {
        self.cmp(|s| Some(s.cycle_throughput))
    }

    /// Checks if request throughput means of two benchmark runs are significantly different.
    /// Returns None if the second benchmark is unset.
    pub fn cmp_req_throughput(&self) -> Option<Significance> {
        self.cmp(|s| Some(s.req_throughput))
    }

    /// Checks if row throughput means of two benchmark runs are significantly different.
    /// Returns None if the second benchmark is unset.
    pub fn cmp_row_throughput(&self) -> Option<Significance> {
        self.cmp(|s| Some(s.row_throughput))
    }

    // Checks if mean response time of two benchmark runs are significantly different.
    // Returns None if the second benchmark is unset.
    pub fn cmp_mean_resp_time(&self) -> Option<Significance> {
        self.cmp(|s| s.request_latency.as_ref().map(|r| r.mean))
    }

    // Checks corresponding response time percentiles of two benchmark runs
    // are statistically different. Returns None if the second benchmark is unset.
    pub fn cmp_resp_time_percentile(&self, p: Percentile) -> Option<Significance> {
        self.cmp(|s| s.request_latency.as_ref().map(|r| r.percentiles.get(p)))
    }

    /// Checks if the mean of a workload-defined metric of two benchmark runs
    /// is significantly different. Returns None if the second benchmark is unset.
    pub fn cmp_mean_custom_metric(&self, name: &str) -> Option<Significance> {
        self.cmp(|s| s.custom_metrics.get(name).map(|m| m.distribution.mean))
    }

    /// Checks if corresponding percentiles of a workload-defined metric of two
    /// benchmark runs are significantly different.
    /// Returns None if the second benchmark is unset.
    pub fn cmp_custom_metric_percentile(&self, name: &str, p: Percentile) -> Option<Significance> {
        self.cmp(|s| {
            s.custom_metrics
                .get(name)
                .map(|m| m.distribution.percentiles.get(p))
        })
    }
}

/// Observes requests and computes their statistics such as mean throughput, mean response time,
/// throughput and response time distributions. Computes confidence intervals.
/// Can be also used to split the time-series into smaller sub-samples and to
/// compute statistics for each sub-sample separately.
pub struct Recorder<'a> {
    pub start_time: SystemTime,
    pub end_time: SystemTime,
    pub start_instant: Instant,
    pub end_instant: Instant,
    pub start_cpu_time: ProcessTime,
    pub end_cpu_time: ProcessTime,
    pub cycle_count: u64,
    pub request_count: u64,
    pub request_retry_count: u64,
    pub request_error_count: u64,
    pub throughput_meter: ThroughputMeter,
    pub errors: HashSet<String>,
    pub cycle_error_count: u64,
    pub row_count: u64,
    pub cycle_latency: LatencyDistributionRecorder,
    pub cycle_latency_by_fn: HashMap<String, LatencyDistributionRecorder>,
    pub request_latency: LatencyDistributionRecorder,
    pub custom_metrics: HashMap<String, ValueDistributionRecorder>,
    pub concurrency_meter: TimeSeriesStats,
    log: Vec<Sample>,
    rate_limit: Option<f64>,
    concurrency_limit: NonZeroUsize,
    keep_log: bool,
    hdrh_writer: &'a mut Option<Box<dyn HistogramWriter>>,
}

impl Recorder<'_> {
    /// Creates a new recorder.
    /// The `rate_limit` and `concurrency_limit` parameters are used only as the
    /// reference levels for relative throughput and relative parallelism.
    pub fn start(
        rate_limit: Option<f64>,
        concurrency_limit: NonZeroUsize,
        keep_log: bool,
        hdrh_writer: &mut Option<Box<dyn HistogramWriter>>,
    ) -> Recorder<'_> {
        let start_time = SystemTime::now();
        let start_instant = Instant::now();
        Recorder {
            start_time,
            end_time: start_time,
            start_instant,
            end_instant: start_instant,
            start_cpu_time: ProcessTime::now(),
            end_cpu_time: ProcessTime::now(),
            log: Vec::new(),
            rate_limit,
            concurrency_limit,
            cycle_count: 0,
            request_count: 0,
            request_retry_count: 0,
            request_error_count: 0,
            row_count: 0,
            errors: HashSet::new(),
            cycle_error_count: 0,
            cycle_latency: LatencyDistributionRecorder::default(),
            cycle_latency_by_fn: HashMap::new(),
            request_latency: LatencyDistributionRecorder::default(),
            custom_metrics: HashMap::new(),
            throughput_meter: ThroughputMeter::default(),
            concurrency_meter: TimeSeriesStats::default(),
            keep_log,
            hdrh_writer,
        }
    }

    /// Adds the statistics of the completed request to the already collected statistics.
    /// Called on completion of each sample.
    pub fn record(&mut self, workload_stats: &[WorkloadStats]) -> &Sample {
        assert!(!workload_stats.is_empty());
        let mut current_sample_latency_recorder: Option<
            HashMap<String, LatencyDistributionRecorder>,
        > = if self.hdrh_writer.is_some() {
            Some(HashMap::new())
        } else {
            None
        };
        for s in workload_stats.iter() {
            self.request_latency.add(&s.session_stats.resp_times_ns);
            for (name, recorder) in &s.session_stats.custom_metrics {
                self.custom_metrics
                    .entry(name.clone())
                    .or_default()
                    .add(recorder);
            }
            for fs in &s.function_stats {
                self.cycle_latency.add(&fs.call_latency);
                self.cycle_latency_by_fn
                    .entry(fs.function.name.clone())
                    .or_default()
                    .add(&fs.call_latency);
                if let Some(ref mut recorder) = current_sample_latency_recorder {
                    recorder
                        .entry(fs.function.name.clone())
                        .or_default()
                        .add(&fs.call_latency);
                }
            }
        }
        let sample = Sample::new(self.start_instant, workload_stats);
        self.cycle_count += sample.cycle_count;
        self.cycle_error_count += sample.cycle_error_count;
        self.request_count += sample.request_count;
        self.request_retry_count += sample.req_retry_count;
        self.request_error_count += sample.req_error_count;
        self.row_count += sample.row_count;
        self.throughput_meter.record(sample.cycle_count);
        self.concurrency_meter
            .record(sample.mean_queue_len as f64, sample.duration_s as f64);
        if self.errors.len() < MAX_KEPT_ERRORS {
            self.errors.extend(sample.req_errors.iter().cloned());
        }
        if !self.keep_log {
            self.log.clear();
        }

        // Write HDR histogram data
        if let Some(hdrh_writer) = self.hdrh_writer {
            if let Some(ref recorder) = current_sample_latency_recorder {
                let interval_start_time = Duration::from_millis((sample.time_s * 1000.0) as u64);
                let interval_duration = Duration::from_millis((sample.duration_s * 1000.0) as u64);
                for (fn_name, fn_latencies) in recorder.iter() {
                    hdrh_writer
                        .write_histogram(
                            &fn_latencies.distribution().histogram.0,
                            interval_start_time,
                            interval_duration,
                            interval_log::Tag::new(&format!("fn--{fn_name}")).expect("REASON"),
                        )
                        .unwrap();
                }
            }
        }

        self.log.push(sample);
        self.log.last().unwrap()
    }

    /// Stops the recording, computes the statistics and returns them as the new object.
    pub fn finish(
        mut self,
        run_metadata: HashMap<String, String>,
        metric_orientations: HashMap<String, i8>,
    ) -> BenchmarkStats {
        self.end_time = SystemTime::now();
        self.end_instant = Instant::now();
        self.end_cpu_time = ProcessTime::now();

        let elapsed_time_s = (self.end_instant - self.start_instant).as_secs_f64();
        let cpu_time_s = self
            .end_cpu_time
            .duration_since(self.start_cpu_time)
            .as_secs_f64();
        let cpu_util = 100.0 * cpu_time_s / elapsed_time_s / num_cpus::get() as f64;

        let cycle_throughput = self.throughput_meter.throughput();
        let cycle_throughput_ratio = self.rate_limit.map(|r| 100.0 * cycle_throughput.value / r);
        let req_throughput =
            cycle_throughput * (self.request_count as f64 / self.cycle_count as f64);
        let row_throughput = cycle_throughput * (self.row_count as f64 / self.cycle_count as f64);
        let concurrency = self.concurrency_meter.mean();
        let concurrency_ratio = 100.0 * concurrency.value / self.concurrency_limit.get() as f64;

        if !self.keep_log {
            self.log.clear();
        }

        BenchmarkStats {
            start_time: self.start_time.into(),
            end_time: self.end_time.into(),
            elapsed_time_s,
            cpu_time_s,
            cpu_util,
            cycle_count: self.cycle_count,
            errors: self.errors.into_iter().collect(),
            error_count: self.cycle_error_count,
            errors_ratio: not_nan(100.0 * self.cycle_error_count as f64 / self.cycle_count as f64),
            request_count: self.request_count,
            request_retry_count: self.request_retry_count,
            request_retry_per_request: not_nan(
                self.request_retry_count as f64 / self.request_count as f64,
            ),
            requests_per_cycle: self.request_count as f64 / self.cycle_count as f64,
            row_count: self.row_count,
            row_count_per_req: not_nan(self.row_count as f64 / self.request_count as f64),
            cycle_throughput,
            cycle_throughput_ratio,
            req_throughput,
            row_throughput,
            cycle_latency: self.cycle_latency.distribution_with_errors(),
            cycle_latency_by_fn: self
                .cycle_latency_by_fn
                .into_iter()
                .map(|(k, v)| (k, v.distribution_with_errors()))
                .collect(),
            request_latency: if self.request_count > 0 {
                Some(self.request_latency.distribution_with_errors())
            } else {
                None
            },
            custom_metrics: self
                .custom_metrics
                .into_iter()
                .map(|(k, v)| {
                    let orientation = metric_orientations.get(&k).copied().unwrap_or(0);
                    let metric = CustomMetric {
                        distribution: v.distribution_with_errors(),
                        orientation,
                    };
                    (k, metric)
                })
                .collect(),
            concurrency,
            concurrency_ratio,
            run_metadata,
            log: self.log,
        }
    }
}

#[cfg(test)]
mod test {
    use crate::stats::{ln_gamma, regularized_incomplete_beta, students_t_cdf, t_test, Mean};

    fn sample_benchmark_stats() -> super::BenchmarkStats {
        use super::latency::LatencyDistributionRecorder;
        let mean = Mean {
            n: 1,
            value: 1.0,
            std_err: None,
        };
        super::BenchmarkStats {
            start_time: chrono::Local::now(),
            end_time: chrono::Local::now(),
            elapsed_time_s: 1.0,
            cpu_time_s: 0.5,
            cpu_util: 50.0,
            cycle_count: 10,
            request_count: 10,
            requests_per_cycle: 1.0,
            request_retry_count: 0,
            request_retry_per_request: Some(0.0),
            errors: Vec::new(),
            error_count: 0,
            errors_ratio: Some(0.0),
            row_count: 0,
            row_count_per_req: Some(0.0),
            cycle_throughput: mean,
            cycle_throughput_ratio: None,
            req_throughput: mean,
            row_throughput: mean,
            cycle_latency: LatencyDistributionRecorder::default().distribution(),
            cycle_latency_by_fn: std::collections::HashMap::new(),
            request_latency: None,
            custom_metrics: std::collections::HashMap::new(),
            concurrency: mean,
            concurrency_ratio: 100.0,
            run_metadata: std::collections::HashMap::new(),
            log: Vec::new(),
        }
    }

    #[test]
    fn sample_sums_cycle_errors_of_all_functions_and_workers() {
        use crate::exec::workload::{FnRef, FnStats, WorkloadStats};
        use crate::stats::session::SessionStats;
        use std::time::{Duration, Instant};

        let start_time = Instant::now();
        let end_time = start_time + Duration::from_secs(1);
        let fn_stats = |name: &str, error_count: u64| {
            let mut stats = FnStats::new(FnRef::new(name));
            for _ in 0..error_count {
                stats.operation_failed(Duration::from_millis(1));
            }
            stats
        };
        let worker_stats = |write_errors: u64, read_errors: u64| WorkloadStats {
            start_time,
            end_time,
            function_stats: vec![
                fn_stats("write", write_errors),
                fn_stats("read", read_errors),
            ],
            session_stats: SessionStats::new(),
        };

        let sample = super::Sample::new(start_time, &[worker_stats(1, 2), worker_stats(4, 0)]);
        assert_eq!(sample.cycle_error_count, 7);
    }

    #[test]
    fn benchmark_stats_run_metadata_roundtrips_through_json() {
        let mut stats = sample_benchmark_stats();
        stats
            .run_metadata
            .insert("dataset".to_string(), "test_dataset".to_string());

        let json = serde_json::to_string(&stats).unwrap();
        let parsed: super::BenchmarkStats = serde_json::from_str(&json).unwrap();
        assert_eq!(
            parsed.run_metadata.get("dataset"),
            Some(&"test_dataset".to_string())
        );
    }

    #[test]
    fn benchmark_stats_from_older_latte_versions_still_loads() {
        // Reports generated before the run_metadata and custom_metrics fields
        // existed must keep loading.
        let json = serde_json::to_string(&sample_benchmark_stats()).unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value.as_object_mut().unwrap().remove("run_metadata");
        value.as_object_mut().unwrap().remove("custom_metrics");
        let parsed: super::BenchmarkStats = serde_json::from_value(value).unwrap();
        assert!(parsed.run_metadata.is_empty());
        assert!(parsed.custom_metrics.is_empty());
    }

    #[test]
    fn benchmark_stats_custom_metrics_roundtrip_through_json() {
        let mut stats = sample_benchmark_stats();
        let mut recorder = crate::stats::value::ValueDistributionRecorder::default();
        recorder.record(crate::stats::value::MetricValue(0.9933));
        stats.custom_metrics.insert(
            "recall".to_string(),
            super::CustomMetric {
                distribution: recorder.distribution(),
                orientation: 1,
            },
        );

        let json = serde_json::to_string(&stats).unwrap();
        let parsed: super::BenchmarkStats = serde_json::from_str(&json).unwrap();
        let recall = parsed.custom_metrics.get("recall").unwrap();
        assert!((recall.distribution.mean.value - 0.9933).abs() < 0.001);
        assert_eq!(recall.orientation, 1);

        // Entries without an orientation (older reports) must default to neutral.
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value["custom_metrics"]["recall"]
            .as_object_mut()
            .unwrap()
            .remove("orientation");
        let parsed: super::BenchmarkStats = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.custom_metrics.get("recall").unwrap().orientation, 0);
    }

    #[test]
    fn cmp_custom_metric_computes_significance() {
        let recall_metric = |values: &[f64]| {
            let mut recorder = crate::stats::value::ValueDistributionRecorder::default();
            for v in values {
                recorder.record(crate::stats::value::MetricValue(*v));
            }
            super::CustomMetric {
                distribution: recorder.distribution_with_errors(),
                orientation: 1,
            }
        };
        let mut v1 = sample_benchmark_stats();
        let mut v2 = sample_benchmark_stats();
        v1.custom_metrics
            .insert("recall".to_string(), recall_metric(&[0.97, 0.98, 0.99]));
        v2.custom_metrics
            .insert("recall".to_string(), recall_metric(&[0.97, 0.98, 0.99]));

        let cmp = super::BenchmarkCmp {
            v1: &v1,
            v2: Some(&v2),
        };
        // Identical distributions must not be reported as significantly different.
        let significance = cmp.cmp_mean_custom_metric("recall").unwrap();
        assert!(significance.0 > 0.05);
        assert!(cmp.cmp_mean_custom_metric("no_such_metric").is_none());

        let single = super::BenchmarkCmp { v1: &v1, v2: None };
        assert!(single.cmp_mean_custom_metric("recall").is_none());
    }

    #[test]
    fn ln_gamma_known_values() {
        // Γ(1) = 1, ln(1) = 0
        assert!((ln_gamma(1.0)).abs() < 1e-12);
        // Γ(2) = 1, ln(1) = 0
        assert!((ln_gamma(2.0)).abs() < 1e-12);
        // Γ(0.5) = √π
        assert!((ln_gamma(0.5) - (std::f64::consts::PI.sqrt().ln())).abs() < 1e-10);
        // Γ(5) = 24, ln(24) ≈ 3.1780538303
        assert!((ln_gamma(5.0) - 24.0_f64.ln()).abs() < 1e-10);
        // Γ(10) = 362880
        assert!((ln_gamma(10.0) - 362880.0_f64.ln()).abs() < 1e-8);
    }

    #[test]
    fn incomplete_beta_boundary_values() {
        assert_eq!(regularized_incomplete_beta(0.0, 2.0, 3.0), 0.0);
        assert_eq!(regularized_incomplete_beta(1.0, 2.0, 3.0), 1.0);
    }

    #[test]
    fn incomplete_beta_symmetry() {
        // I_x(a,b) = 1 - I_{1-x}(b,a)
        let x = 0.3;
        let a = 2.5;
        let b = 3.5;
        let lhs = regularized_incomplete_beta(x, a, b);
        let rhs = 1.0 - regularized_incomplete_beta(1.0 - x, b, a);
        assert!((lhs - rhs).abs() < 1e-12);
    }

    #[test]
    fn incomplete_beta_known_values() {
        // I_{0.5}(1, 1) = 0.5 (uniform distribution)
        assert!((regularized_incomplete_beta(0.5, 1.0, 1.0) - 0.5).abs() < 1e-12);
        // I_{0.5}(2, 2) = 0.5 (symmetric beta)
        assert!((regularized_incomplete_beta(0.5, 2.0, 2.0) - 0.5).abs() < 1e-12);
        // I_{0.5}(3, 3) = 0.5 (symmetric beta)
        assert!((regularized_incomplete_beta(0.5, 3.0, 3.0) - 0.5).abs() < 1e-12);
    }

    #[test]
    fn students_t_cdf_symmetry() {
        // CDF(0, ν) = 0.5 for any ν
        assert!((students_t_cdf(0.0, 1.0) - 0.5).abs() < 1e-12);
        assert!((students_t_cdf(0.0, 10.0) - 0.5).abs() < 1e-12);
        assert!((students_t_cdf(0.0, 100.0) - 0.5).abs() < 1e-12);
    }

    #[test]
    fn students_t_cdf_antisymmetry() {
        // CDF(-t, ν) = 1 - CDF(t, ν)
        for &df in &[1.0, 5.0, 30.0, 100.0] {
            for &t in &[0.5, 1.0, 2.0, 3.0] {
                let sum = students_t_cdf(t, df) + students_t_cdf(-t, df);
                assert!((sum - 1.0).abs() < 1e-12, "df={df}, t={t}, sum={sum}");
            }
        }
    }

    #[test]
    fn students_t_cdf_known_values() {
        // For df=1 (Cauchy distribution), CDF(1) = 0.75
        assert!((students_t_cdf(1.0, 1.0) - 0.75).abs() < 1e-10);
        // For large df, should approach standard normal CDF
        // Normal CDF(1.96) ≈ 0.975
        assert!((students_t_cdf(1.96, 1e6) - 0.975).abs() < 1e-3);
    }

    #[test]
    fn students_t_cdf_invalid_inputs() {
        assert!(students_t_cdf(1.0, 0.0).is_nan());
        assert!(students_t_cdf(1.0, -1.0).is_nan());
        assert!(students_t_cdf(f64::NAN, 5.0).is_nan());
        assert!(students_t_cdf(1.0, f64::NAN).is_nan());
    }

    #[test]
    fn t_test_same() {
        let mean1 = Mean {
            n: 100,
            value: 1.0,
            std_err: Some(0.1),
        };
        let mean2 = Mean {
            n: 100,
            value: 1.0,
            std_err: Some(0.2),
        };
        assert!(t_test(&mean1, &mean2) > 0.9999);
    }

    #[test]
    fn t_test_different() {
        let mean1 = Mean {
            n: 100,
            value: 1.0,
            std_err: Some(0.1),
        };
        let mean2 = Mean {
            n: 100,
            value: 1.3,
            std_err: Some(0.1),
        };
        assert!(t_test(&mean1, &mean2) < 0.05);
        assert!(t_test(&mean2, &mean1) < 0.05);

        let mean1 = Mean {
            n: 10000,
            value: 1.0,
            std_err: Some(0.0),
        };
        let mean2 = Mean {
            n: 10000,
            value: 1.329,
            std_err: Some(0.1),
        };
        assert!(t_test(&mean1, &mean2) < 0.0011);
        assert!(t_test(&mean2, &mean1) < 0.0011);
    }

    #[test]
    fn t_test_missing_std_err() {
        // Missing std_err on either side should return 1.0
        let with_err = Mean {
            n: 100,
            value: 1.0,
            std_err: Some(0.1),
        };
        let no_err = Mean {
            n: 100,
            value: 2.0,
            std_err: None,
        };
        assert_eq!(t_test(&with_err, &no_err), 1.0);
        assert_eq!(t_test(&no_err, &with_err), 1.0);
        assert_eq!(t_test(&no_err, &no_err), 1.0);
    }

    #[test]
    fn t_test_both_zero_std_err() {
        // Both std_err = 0 with same value: t=0/0=NaN, freedom=NaN → should return 1.0
        let mean1 = Mean {
            n: 100,
            value: 1.0,
            std_err: Some(0.0),
        };
        let mean2 = Mean {
            n: 100,
            value: 1.0,
            std_err: Some(0.0),
        };
        let result = t_test(&mean1, &mean2);
        assert!(
            (0.0..=1.0).contains(&result),
            "t_test with zero errors should return a valid probability, got {result}"
        );
    }

    #[test]
    fn t_test_symmetry() {
        // t_test(a, b) should equal t_test(b, a) regardless of which is larger
        let mean1 = Mean {
            n: 50,
            value: 10.0,
            std_err: Some(0.5),
        };
        let mean2 = Mean {
            n: 200,
            value: 11.0,
            std_err: Some(0.3),
        };
        let p1 = t_test(&mean1, &mean2);
        let p2 = t_test(&mean2, &mean1);
        assert!(
            (p1 - p2).abs() < 1e-12,
            "t_test should be symmetric: {p1} != {p2}"
        );
    }

    #[test]
    fn t_test_result_in_valid_range() {
        // p-value must always be in [0, 1]
        let cases = vec![
            (100, 1.0, 0.1, 100, 1.0, 0.1),             // identical
            (100, 1.0, 0.1, 100, 100.0, 0.1),           // very different
            (2, 1.0, 0.5, 2, 1.1, 0.5),                 // small n
            (100000, 1.0, 0.001, 100000, 1.001, 0.001), // large n, tiny difference
        ];
        for (n1, v1, e1, n2, v2, e2) in cases {
            let m1 = Mean {
                n: n1,
                value: v1,
                std_err: Some(e1),
            };
            let m2 = Mean {
                n: n2,
                value: v2,
                std_err: Some(e2),
            };
            let p = t_test(&m1, &m2);
            assert!(
                (0.0..=1.0).contains(&p),
                "t_test result out of range [0,1]: {p} for n=({n1},{n2}), v=({v1},{v2}), e=({e1},{e2})"
            );
        }
    }
}
