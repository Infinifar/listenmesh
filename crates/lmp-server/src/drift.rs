//! Diagnostic drift canaries and histogram names for metrics exporters.

use std::collections::BTreeMap;

use lmp_core::message::{ClientId, Extension, ReportDrift, RoomId, Timeline};
use lmp_core::time::{HostTime, Rev};
use lmp_core::timeline::position_at;
use metrics::{Label, gauge, histogram};

/// Signed device position minus the expected position, in milliseconds.
pub const DRIFT_METRIC: &str = "listenmesh_drift_ms";
/// Absolute device position error, in milliseconds.
pub const ABS_DRIFT_METRIC: &str = "listenmesh_abs_drift_ms";
/// Median signed error across distinct recent responders, in milliseconds.
pub const MEDIAN_DRIFT_METRIC: &str = "listenmesh_median_drift_ms";
/// Median absolute error across distinct recent responders, in milliseconds.
pub const MEDIAN_ABS_DRIFT_METRIC: &str = "listenmesh_median_abs_drift_ms";
/// Number of distinct recent responders used for the median.
pub const DRIFT_SAMPLE_MEMBERS_METRIC: &str = "listenmesh_drift_sample_members";

const INTERVAL_NS: u64 = 30_000_000_000;
const RESPONSE_TIMEOUT_NS: u64 = 3_000_000_000;
const PRESENTATION_MARGIN_NS: u64 = 1_000_000_000;
const MAX_ERROR_MS: u64 = 1_000;
const SAMPLE_LIFETIME_NS: u64 = 300_000_000_000;
const MIN_MEDIAN_MEMBERS: usize = 3;

#[derive(Debug)]
struct Request {
    seq: u32,
    client: ClientId,
    timeline: Rev,
    sent_at: HostTime,
}

#[derive(Debug)]
struct Sample {
    error_ms: i32,
    expires_at: HostTime,
}

#[derive(Debug)]
pub(crate) struct DriftCanary {
    next_at: Option<HostTime>,
    request: Option<Request>,
    next_seq: u32,
    labels: [Label; 2],
    recent: BTreeMap<ClientId, Sample>,
}

impl DriftCanary {
    pub(crate) fn new(room: &RoomId) -> Self {
        Self {
            next_at: None,
            request: None,
            next_seq: 0,
            labels: [
                Label::new("room", room.0.clone()),
                Label::new("profile", "control-only"),
            ],
            recent: BTreeMap::new(),
        }
    }

    pub(crate) fn next_at(&self) -> Option<HostTime> {
        self.next_at
    }

    pub(crate) fn poll(&mut self, playing: bool, now: HostTime) -> bool {
        if !playing {
            self.next_at = None;
            self.request = None;
            if !self.recent.is_empty() {
                self.recent.clear();
                self.publish_medians();
            }
            return false;
        }
        let later = now.0.checked_add(INTERVAL_NS).map(HostTime);
        if self.next_at.is_none_or(|at| now < at) {
            self.next_at = self.next_at.or(later);
            return false;
        }
        self.next_at = later;
        if self.expire_samples(now) {
            self.publish_medians();
        }
        true
    }

    pub(crate) fn request(&mut self, client: ClientId, timeline: Rev, now: HostTime) -> Extension {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.request = Some(Request {
            seq,
            client,
            timeline,
            sent_at: now,
        });
        Extension::drift_canary(seq)
    }

    pub(crate) fn member_left(&mut self, client: ClientId, host_left: bool) {
        self.request
            .take_if(|request| host_left || request.client == client);
        if self.recent.remove(&client).is_some() {
            self.publish_medians();
        }
    }

    pub(crate) fn receive(
        &mut self,
        client: ClientId,
        active: &Timeline,
        now: HostTime,
        report: ReportDrift,
    ) {
        let Some(request) = self.request.take_if(|request| {
            request.client == client && request.seq == report.seq && request.timeline == active.rev
        }) else {
            return;
        };
        let lower = HostTime(request.sent_at.0.saturating_sub(PRESENTATION_MARGIN_NS));
        let upper = HostTime(now.0.saturating_add(PRESENTATION_MARGIN_NS));
        let error = report.local_pos_ms.0.abs_diff(report.expected_pos_ms.0);
        if now < request.sent_at
            || now.0.saturating_sub(request.sent_at.0) > RESPONSE_TIMEOUT_NS
            || error > MAX_ERROR_MS
            || !(position_at(active, lower)..=position_at(active, upper))
                .contains(&report.expected_pos_ms)
        {
            return;
        }
        let magnitude = i32::try_from(error).unwrap_or_default();
        let error_ms = if report.local_pos_ms < report.expected_pos_ms {
            -magnitude
        } else {
            magnitude
        };
        // Look up the series for each emission so it can be recreated after
        // the exporter evicts idle metrics while this room is still active.
        histogram!(ABS_DRIFT_METRIC, self.labels.iter()).record(f64::from(magnitude));
        histogram!(DRIFT_METRIC, self.labels.iter()).record(f64::from(error_ms));
        self.expire_samples(now);
        // An identity contributes only its most recent measurement.
        self.recent.insert(
            client,
            Sample {
                error_ms,
                expires_at: HostTime(now.0.saturating_add(SAMPLE_LIFETIME_NS)),
            },
        );
        self.publish_medians();
    }

    fn expire_samples(&mut self, now: HostTime) -> bool {
        let before = self.recent.len();
        self.recent.retain(|_, sample| sample.expires_at > now);
        self.recent.len() != before
    }

    fn publish_medians(&self) {
        gauge!(DRIFT_SAMPLE_MEMBERS_METRIC, self.labels.iter()).set(f64::from(
            u32::try_from(self.recent.len()).unwrap_or(u32::MAX),
        ));
        let signed = gauge!(MEDIAN_DRIFT_METRIC, self.labels.iter());
        let absolute = gauge!(MEDIAN_ABS_DRIFT_METRIC, self.labels.iter());
        if self.recent.len() < MIN_MEDIAN_MEMBERS {
            signed.set(f64::NAN);
            absolute.set(f64::NAN);
            return;
        }
        let mut errors: Vec<_> = self.recent.values().map(|sample| sample.error_ms).collect();
        signed.set(median(&mut errors));
        for error in &mut errors {
            *error = error.abs();
        }
        absolute.set(median(&mut errors));
    }
}

fn median(values: &mut [i32]) -> f64 {
    values.sort_unstable();
    let upper = values.len() / 2;
    let lower = (values.len() - 1) / 2;
    f64::from(values[lower] + values[upper]) / 2.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use lmp_core::time::{PosMs, Rate};
    use metrics::{
        Counter, Gauge, GaugeFn, Histogram, HistogramFn, Key, KeyName, Metadata, Recorder,
        SharedString, Unit,
    };

    #[derive(Default)]
    struct Samples(Mutex<Vec<f64>>);

    impl HistogramFn for Samples {
        fn record(&self, value: f64) {
            if let Ok(mut samples) = self.0.lock() {
                samples.push(value);
            }
        }
    }

    #[derive(Default)]
    struct Latest(Mutex<f64>);

    impl GaugeFn for Latest {
        fn increment(&self, value: f64) {
            if let Ok(mut current) = self.0.lock() {
                *current += value;
            }
        }

        fn decrement(&self, value: f64) {
            self.increment(-value);
        }

        fn set(&self, value: f64) {
            if let Ok(mut current) = self.0.lock() {
                *current = value;
            }
        }
    }

    #[derive(Default)]
    struct DriftRecorder {
        signed: Arc<Samples>,
        absolute: Arc<Samples>,
        median_signed: Arc<Latest>,
        median_abs: Arc<Latest>,
        sample_members: Arc<Latest>,
    }

    impl Recorder for DriftRecorder {
        fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
        fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
        fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}

        fn register_counter(&self, _: &Key, _: &Metadata<'_>) -> Counter {
            Counter::noop()
        }

        fn register_gauge(&self, key: &Key, _: &Metadata<'_>) -> Gauge {
            match key.name() {
                MEDIAN_DRIFT_METRIC => Gauge::from_arc(self.median_signed.clone()),
                MEDIAN_ABS_DRIFT_METRIC => Gauge::from_arc(self.median_abs.clone()),
                DRIFT_SAMPLE_MEMBERS_METRIC => Gauge::from_arc(self.sample_members.clone()),
                _ => Gauge::noop(),
            }
        }

        fn register_histogram(&self, key: &Key, _: &Metadata<'_>) -> Histogram {
            match key.name() {
                DRIFT_METRIC => Histogram::from_arc(self.signed.clone()),
                ABS_DRIFT_METRIC => Histogram::from_arc(self.absolute.clone()),
                _ => Histogram::noop(),
            }
        }
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn room_medians_use_one_recent_sample_per_responder() -> Result<(), &'static str> {
        let recorder = DriftRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let signed = &recorder.median_signed;
        let absolute = &recorder.median_abs;
        let count = &recorder.sample_members;
        let mut canary = DriftCanary::new(&RoomId("median-test".into()));
        let timeline = Timeline {
            base_host_time: HostTime(0),
            base_pos_ms: PosMs(0),
            rate: Rate::NORMAL,
            rev: Rev(1),
        };
        assert!(!canary.poll(true, HostTime(0)));
        for (round, (id, error_ms)) in [(1, -10), (2, 20), (3, 900), (3, 999)]
            .into_iter()
            .enumerate()
        {
            let now =
                HostTime((u64::try_from(round).map_err(|_| "sample round")? + 1) * INTERVAL_NS);
            let client = ClientId([id; 16]);
            let seq = canary
                .request(client, timeline.rev, now)
                .drift_canary_seq()
                .ok_or("canary sequence")?;
            let position = position_at(&timeline, now);
            canary.receive(
                client,
                &timeline,
                now,
                ReportDrift {
                    seq,
                    local_pos_ms: PosMs(position.0.saturating_add_signed(error_ms)),
                    expected_pos_ms: position,
                },
            );
        }
        assert_eq!(*signed.0.lock().map_err(|_| "signed median")?, 20.0);
        assert_eq!(*absolute.0.lock().map_err(|_| "absolute median")?, 20.0);
        assert_eq!(*count.0.lock().map_err(|_| "responder count")?, 3.0);
        assert!(canary.poll(true, HostTime(SAMPLE_LIFETIME_NS + 5 * INTERVAL_NS)));
        assert!(signed.0.lock().map_err(|_| "signed median")?.is_nan());
        assert!(absolute.0.lock().map_err(|_| "absolute median")?.is_nan());
        assert_eq!(*count.0.lock().map_err(|_| "responder count")?, 0.0);
        Ok(())
    }

    #[test]
    fn records_one_plausible_reply_per_matching_request() -> Result<(), &'static str> {
        let recorder = DriftRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let signed = &recorder.signed;
        let absolute = &recorder.absolute;
        let mut canary = DriftCanary::new(&RoomId("test".into()));
        let client = ClientId([1; 16]);
        let timeline = Timeline {
            base_host_time: HostTime(0),
            base_pos_ms: PosMs(0),
            rate: Rate::NORMAL,
            rev: Rev(1),
        };
        let now = HostTime(INTERVAL_NS);
        let seq = canary
            .request(client, timeline.rev, now)
            .drift_canary_seq()
            .ok_or("canary sequence")?;
        let good = ReportDrift {
            seq,
            local_pos_ms: PosMs(29_993),
            expected_pos_ms: PosMs(30_000),
        };
        canary.receive(ClientId([2; 16]), &timeline, now, good);
        canary.receive(
            client,
            &timeline,
            now,
            ReportDrift {
                seq: seq.wrapping_add(1),
                ..good
            },
        );
        let superseded = Timeline {
            rev: Rev(2),
            ..timeline
        };
        canary.receive(client, &superseded, now, good);
        canary.receive(client, &timeline, now, good);
        canary.receive(client, &timeline, now, good);

        let implausible = [
            (now, PosMs(28_999), PosMs(30_000)),
            (now, PosMs(u64::MAX), PosMs(u64::MAX)),
            (
                HostTime(now.0 + RESPONSE_TIMEOUT_NS + 1),
                good.local_pos_ms,
                good.expected_pos_ms,
            ),
        ];
        for (received_at, local_pos_ms, expected_pos_ms) in implausible {
            let seq = canary
                .request(client, timeline.rev, now)
                .drift_canary_seq()
                .ok_or("canary sequence")?;
            canary.receive(
                client,
                &timeline,
                received_at,
                ReportDrift {
                    seq,
                    local_pos_ms,
                    expected_pos_ms,
                },
            );
        }
        assert_eq!(*signed.0.lock().map_err(|_| "signed samples")?, vec![-7.0]);
        assert_eq!(
            *absolute.0.lock().map_err(|_| "absolute samples")?,
            vec![7.0]
        );
        Ok(())
    }
}
