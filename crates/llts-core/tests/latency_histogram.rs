use core::time::Duration;

use llts_core::stats::LatencyHistogram;

#[test]
fn a_small_sample_uses_the_first_bucket_that_reaches_the_requested_rank() {
    let mut histogram = LatencyHistogram::new();
    assert_eq!(histogram.quantile(95), Duration::ZERO);

    histogram.record(Duration::from_micros(12_340));
    for percentile in [0, 50, 95, 100] {
        assert_eq!(
            histogram.quantile(percentile),
            Duration::from_micros(12_400)
        );
    }

    histogram.record(Duration::from_micros(1_050));
    assert_eq!(histogram.quantile(50), Duration::from_micros(1_100));
    assert_eq!(histogram.quantile(95), Duration::from_micros(12_400));

    histogram.record(Duration::from_millis(80));
    assert_eq!(histogram.quantile(99), LatencyHistogram::CEILING);
    assert_eq!(histogram.worst(), Duration::from_millis(80));
}

#[test]
fn decay_counts_only_samples_that_remain_in_the_buckets() {
    let mut histogram = LatencyHistogram::new();
    for _ in 0..4_095 {
        histogram.record(Duration::from_micros(1_050));
    }
    histogram.record(Duration::from_millis(80));

    assert_eq!(histogram.samples(), 2_047);
    assert_eq!(histogram.quantile(100), Duration::from_micros(1_100));
    assert_eq!(histogram.worst(), Duration::from_millis(80));
}
