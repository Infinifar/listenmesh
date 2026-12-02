//! Diagnostic drift canaries and histogram names for metrics exporters.

use lmp_core::message::{ClientId, Extension, ReportDrift, RoomId, Timeline};
use lmp_core::time::{HostTime, Rev};
use lmp_core::timeline::position_at;
use metrics::{Histogram, histogram};

/// Signed device position minus the expected position, in milliseconds.
pub const DRIFT_METRIC: &str = "listenmesh_drift_ms";
/// Absolute device position error, in milliseconds.
pub const ABS_DRIFT_METRIC: &str = "listenmesh_abs_drift_ms";

const INTERVAL_NS: u64 = 30_000_000_000;
const RESPONSE_TIMEOUT_NS: u64 = 3_000_000_000;
const PRESENTATION_MARGIN_NS: u64 = 1_000_000_000;
const MAX_ERROR_MS: u64 = 1_000;

#[derive(Debug)]
struct Request {
    seq: u32,
    client: ClientId,
    timeline: Rev,
    sent_at: HostTime,
}

#[derive(Debug)]
pub(crate) struct DriftCanary {
    next_at: Option<HostTime>,
    request: Option<Request>,
    next_seq: u32,
    signed: Histogram,
    absolute: Histogram,
}

impl DriftCanary {
    pub(crate) fn new(room: &RoomId) -> Self {
        Self {
            next_at: None,
            request: None,
            next_seq: 0,
            signed: histogram!(DRIFT_METRIC, "room" => room.0.clone(), "profile" => "control-only"),
            absolute: histogram!(ABS_DRIFT_METRIC, "room" => room.0.clone(), "profile" => "control-only"),
        }
    }

    pub(crate) fn next_at(&self) -> Option<HostTime> {
        self.next_at
    }

    pub(crate) fn poll(&mut self, playing: bool, now: HostTime) -> bool {
        if !playing {
            self.next_at = None;
            self.request = None;
            return false;
        }
        let later = now.0.checked_add(INTERVAL_NS).map(HostTime);
        if self.next_at.is_none_or(|at| now < at) {
            self.next_at = self.next_at.or(later);
            return false;
        }
        self.next_at = later;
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
        if now.0.saturating_sub(request.sent_at.0) > RESPONSE_TIMEOUT_NS
            || error > MAX_ERROR_MS
            || !(position_at(active, lower)..=position_at(active, upper))
                .contains(&report.expected_pos_ms)
        {
            return;
        }
        let error = f64::from(u32::try_from(error).unwrap_or_default());
        self.absolute.record(error);
        self.signed
            .record(if report.local_pos_ms < report.expected_pos_ms {
                -error
            } else {
                error
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use lmp_core::time::{PosMs, Rate};
    use metrics::HistogramFn;

    #[derive(Default)]
    struct Samples(Mutex<Vec<f64>>);

    impl HistogramFn for Samples {
        fn record(&self, value: f64) {
            if let Ok(mut samples) = self.0.lock() {
                samples.push(value);
            }
        }
    }

    #[test]
    fn records_one_plausible_reply_per_matching_request() -> Result<(), &'static str> {
        let signed = Arc::new(Samples::default());
        let absolute = Arc::new(Samples::default());
        let mut canary = DriftCanary {
            signed: Histogram::from_arc(signed.clone()),
            absolute: Histogram::from_arc(absolute.clone()),
            ..DriftCanary::new(&RoomId("test".into()))
        };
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
