//! Spotify Connect remote volume scheduling, coalescing, and 429 Retry-After handling.
//!
//! Two layers coordinate without stalling other Connect commands:
//! - [`RemoteVolume`] runs on the UI thread to throttle drags to at most one dispatch per
//!   [`DRAG_INTERVAL`], flush the final pending value immediately on release, suppress redundant
//!   sends when the effective wire value (`0..=65535`) did not change, and clear/supersede
//!   pending slider state on mute or device switches.
//! - [`run_volume_worker`] runs on its own Connect async task with at most one HTTP volume
//!   request in flight and a single-slot pending intent so slow connections never replay
//!   intermediate values, HTTP 429 honors `Retry-After` for only the latest still-relevant
//!   active-device intent, and stale responses cannot restore old volume or affect a new target.

use super::{optimistic_volume, set_error, ConnectState};
use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc::UnboundedReceiver, watch};

pub(crate) const DRAG_INTERVAL: f64 = 0.100;
pub(crate) const DISPLAY_HOLD: f64 = 1.2;
pub(crate) const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(1);
pub(crate) const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);
pub(crate) const MAX_RATE_LIMIT_RETRIES: u8 = 3;

/// Quantizes a normalized `0.0..=1.0` volume into the Connect wire range `0..=65535`.
pub(crate) fn raw_volume(volume: f32) -> u32 {
    if !volume.is_finite() {
        return 0;
    }
    (volume.clamp(0.0, 1.0) * 65535.0).round() as u32
}

/// Parses an HTTP `Retry-After` header (integer delay-seconds or RFC 9110 IMF-fixdate).
pub(crate) fn parse_retry_after(header: Option<&str>, now: SystemTime) -> Duration {
    let Some(raw) = header.map(str::trim).filter(|s| !s.is_empty()) else {
        return DEFAULT_RETRY_AFTER;
    };
    if let Ok(secs) = raw.parse::<u64>() {
        return Duration::from_secs(secs).min(MAX_RETRY_AFTER);
    }
    if let Some(target) = parse_imf_fixdate(raw) {
        return target
            .duration_since(now)
            .unwrap_or(Duration::ZERO)
            .min(MAX_RETRY_AFTER);
    }
    DEFAULT_RETRY_AFTER
}

/// Parses RFC 9110 IMF-fixdate: `"Sun, 06 Nov 1994 08:49:37 GMT"`.
fn parse_imf_fixdate(s: &str) -> Option<SystemTime> {
    let rest = s.split_once(", ")?.1.trim();
    let mut parts = rest.split_ascii_whitespace();
    let day: u32 = parts.next()?.parse().ok()?;
    let month: u32 = match parts.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts.next()?.parse().ok()?;
    let time_part = parts.next()?;
    if parts.next()? != "GMT" || parts.next().is_some() {
        return None;
    }
    let mut hms = time_part.split(':');
    let hour: u64 = hms.next()?.parse().ok()?;
    let minute: u64 = hms.next()?.parse().ok()?;
    let second: u64 = hms.next()?.parse().ok()?;
    if hms.next().is_some() || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    if year < 1970 {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    if days < 0 {
        return None;
    }
    let secs = (days as u64)
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second.min(59))?;
    UNIX_EPOCH.checked_add(Duration::from_secs(secs))
}

fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
            if leap { 29 } else { 28 }
        }
        _ => return None,
    };
    if day == 0 || day > max_day {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe as i64 - 719_468)
}

/// Worker-published remote volume delivery status carried inside [`ConnectState`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VolumeStatus {
    /// Device currently targeted by an in-flight or scheduled-retry volume update.
    pub active_target: Option<String>,
    /// True while a volume HTTP request is in flight or waiting on a 429 retry.
    pub busy: bool,
    /// Last volume confirmed by the server for the current remote target.
    pub confirmed: Option<(String, u32)>,
    /// Incremented whenever a non-superseded volume delivery fails.
    pub failure_seq: u64,
    /// Set when the last failure indicated volume is controlled on the device.
    pub unsupported: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PollAction {
    None,
    Cancel,
    Send { target: String, raw: u32 },
    Wait(Duration),
}

/// UI-side optimistic volume hold and drag/release scheduler for the active Connect device.
#[derive(Clone, Debug)]
pub struct RemoteVolume {
    pub target: String,
    pub value: f32,
    desired_raw: u32,
    dispatched_raw: Option<u32>,
    dragging: bool,
    flush_now: bool,
    failed: bool,
    changed_at: Option<f64>,
    sent_at: f64,
    failure_seq: u64,
}

impl RemoteVolume {
    /// Records a slider drag or discrete volume edit.
    /// Returns `true` if the target changed from a previous remote target (caller should cancel).
    pub(crate) fn update(
        slot: &mut Option<Self>,
        target: String,
        value: f32,
        now: f64,
        dragging: bool,
        device_raw: Option<u32>,
        status: &VolumeStatus,
    ) -> bool {
        let value = if value.is_finite() { value.clamp(0.0, 1.0) } else { 0.0 };
        let raw = raw_volume(value);
        if let Some(rv) = slot.as_mut().filter(|rv| rv.target == target) {
            rv.value = value;
            rv.desired_raw = raw;
            rv.dragging = dragging;
            if !dragging {
                rv.flush_now = true;
            }
            rv.failed = false;
            rv.changed_at = Some(now);
            return false;
        }
        let switched = slot.is_some();
        let baseline = status
            .confirmed
            .as_ref()
            .filter(|(t, _)| t == &target)
            .map(|(_, r)| *r)
            .or(device_raw);
        *slot = Some(Self {
            target,
            value,
            desired_raw: raw,
            dispatched_raw: baseline,
            dragging,
            flush_now: !dragging,
            failed: false,
            changed_at: Some(now),
            sent_at: f64::NEG_INFINITY,
            failure_seq: status.failure_seq,
        });
        switched
    }

    /// Marks the end of a slider drag, scheduling an immediate flush if the final intent is
    /// not yet confirmed or in flight.
    pub(crate) fn release(slot: &mut Option<Self>, target: &str, value: f32, now: f64) {
        let Some(rv) = slot.as_mut().filter(|rv| rv.target == target) else {
            return;
        };
        let value = if value.is_finite() { value.clamp(0.0, 1.0) } else { 0.0 };
        rv.value = value;
        rv.desired_raw = raw_volume(value);
        rv.dragging = false;
        rv.flush_now = true;
        rv.failed = false;
        rv.changed_at = Some(now);
    }

    /// Applies an immediate direct command (mute, unmute, hotkey, extension).
    /// Discards any pending slider throttle state and returns `Some(raw)` when Connect should
    /// dispatch the new effective value (or supersede an active/in-flight update).
    pub(crate) fn apply_direct(
        slot: &mut Option<Self>,
        target: String,
        value: f32,
        device_raw: Option<u32>,
        status: &VolumeStatus,
    ) -> Option<u32> {
        let value = if value.is_finite() { value.clamp(0.0, 1.0) } else { 0.0 };
        let raw = raw_volume(value);
        let had_pending_or_different = slot.as_ref().is_some_and(|rv| {
            rv.target != target
                || rv.desired_raw != raw
                || rv.dispatched_raw != Some(raw)
                || rv.dragging
                || rv.flush_now
                || rv.failed
        });
        let worker_busy_for_target =
            status.busy && status.active_target.as_deref() == Some(target.as_str());
        let known_raw = status
            .confirmed
            .as_ref()
            .filter(|(t, _)| t == &target)
            .map(|(_, r)| *r)
            .or(device_raw);
        let should_send =
            had_pending_or_different || worker_busy_for_target || known_raw != Some(raw);
        *slot = Some(Self {
            target,
            value,
            desired_raw: raw,
            dispatched_raw: Some(raw),
            dragging: false,
            flush_now: false,
            failed: false,
            changed_at: None,
            sent_at: f64::NEG_INFINITY,
            failure_seq: status.failure_seq,
        });
        should_send.then_some(raw)
    }

    /// Advances the UI-side scheduler on each frame tick.
    pub(crate) fn poll(
        slot: &mut Option<Self>,
        now: f64,
        active_target: Option<&str>,
        target_locked: bool,
        status: &VolumeStatus,
    ) -> PollAction {
        let Some(rv) = slot.as_mut() else {
            return PollAction::None;
        };
        if target_locked || active_target != Some(rv.target.as_str()) {
            *slot = None;
            return PollAction::Cancel;
        }
        if status.failure_seq != rv.failure_seq {
            rv.failure_seq = status.failure_seq;
            if status.unsupported {
                *slot = None;
                return PollAction::None;
            }
            let failure_matches_desired = rv.dispatched_raw == Some(rv.desired_raw);
            rv.dispatched_raw = status
                .confirmed
                .as_ref()
                .filter(|(t, _)| t == &rv.target)
                .map(|(_, r)| *r);
            if failure_matches_desired {
                // Retain the unconfirmed final intent without tight-looping; a subsequent
                // release or edit will immediately retry it.
                rv.failed = true;
                rv.changed_at = Some(now);
            }
        }
        let changed_at = *rv.changed_at.get_or_insert(now);
        let dirty = !rv.failed && rv.dispatched_raw != Some(rv.desired_raw);
        if dirty {
            if rv.flush_now || !rv.dragging || now - rv.sent_at >= DRAG_INTERVAL {
                let target = rv.target.clone();
                let raw = rv.desired_raw;
                rv.dispatched_raw = Some(raw);
                rv.sent_at = now;
                rv.flush_now = false;
                return PollAction::Send { target, raw };
            }
            let remaining = (DRAG_INTERVAL - (now - rv.sent_at)).max(0.005);
            return PollAction::Wait(Duration::from_secs_f64(remaining));
        }
        rv.flush_now = false;
        let busy_for_target =
            status.busy && status.active_target.as_deref() == Some(rv.target.as_str());
        if !rv.dragging && !busy_for_target && now - changed_at > DISPLAY_HOLD {
            *slot = None;
        }
        PollAction::None
    }
}

/// Commands delivered from the Connect link loop to the dedicated volume worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum VolumeCmd {
    Set {
        target: String,
        raw: u32,
    },
    Cancel,
    ClusterSync {
        active: Option<String>,
        volume_raw: Option<u32>,
    },
}

/// Outcome of a single Connect volume HTTP request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum VolumeOutcome {
    Ok,
    Unsupported,
    RateLimited(Duration),
    Error(&'static str),
}

struct PendingVolume {
    target: String,
    raw: u32,
    generation: u64,
    retries: u8,
}

struct InFlightMeta {
    target: String,
    raw: u32,
    generation: u64,
    retries: u8,
}

fn target_allows_volume(view: &watch::Sender<ConnectState>, target: &str) -> bool {
    if target.is_empty() {
        return false;
    }
    let state = view.borrow();
    state.cluster.as_ref().is_some_and(|cluster| {
        cluster.active_device_id == target
            && cluster
                .device(target)
                .is_some_and(|d| !d.disable_volume && !d.is_offline)
    })
}

fn effective_confirmed(
    view: &watch::Sender<ConnectState>,
    confirmed: &Option<(String, u32)>,
    target: &str,
) -> Option<u32> {
    if let Some((t, raw)) = confirmed.as_ref() {
        if t == target {
            return Some(*raw);
        }
    }
    view.borrow()
        .cluster
        .as_ref()
        .and_then(|c| c.device(target))
        .map(|d| d.volume_raw)
}

fn publish_status(
    view: &watch::Sender<ConnectState>,
    active_target: Option<String>,
    busy: bool,
    confirmed: &Option<(String, u32)>,
    record_failure: Option<bool>,
) {
    view.send_modify(|s| {
        s.volume.active_target = active_target;
        s.volume.busy = busy;
        s.volume.confirmed = confirmed.clone();
        if let Some(unsupported) = record_failure {
            s.volume.failure_seq = s.volume.failure_seq.wrapping_add(1);
            s.volume.unsupported = unsupported;
        }
    });
}

struct WorkerState<F> {
    generation: u64,
    pending: Option<PendingVolume>,
    in_flight: Option<(InFlightMeta, Pin<Box<F>>)>,
    retry_at: Option<tokio::time::Instant>,
    confirmed: Option<(String, u32)>,
    last_target: Option<String>,
}

impl<F> WorkerState<F> {
    fn new() -> Self {
        Self {
            generation: 0,
            pending: None,
            in_flight: None,
            retry_at: None,
            confirmed: None,
            last_target: None,
        }
    }

    fn apply_cmd(&mut self, view: &watch::Sender<ConnectState>, cmd: VolumeCmd) {
        match cmd {
            VolumeCmd::Set { target, raw } => {
                let raw = raw.min(65535);
                if !target_allows_volume(view, &target) {
                    if self.pending.as_ref().is_some_and(|p| p.target == target) {
                        self.pending = None;
                    }
                    let busy = self.in_flight.is_some() || self.pending.is_some();
                    let active = self
                        .in_flight
                        .as_ref()
                        .map(|(m, _)| m.target.clone())
                        .or_else(|| self.pending.as_ref().map(|p| p.target.clone()));
                    publish_status(view, active, busy, &self.confirmed, None);
                    return;
                }
                if self.last_target.as_deref() != Some(target.as_str()) {
                    self.confirmed = None;
                    self.last_target = Some(target.clone());
                }
                let matches_current_in_flight = self.in_flight.as_ref().is_some_and(|(m, _)| {
                    m.target == target && m.raw == raw && m.generation == self.generation
                });
                if matches_current_in_flight {
                    self.pending = None;
                } else if self.in_flight.is_none()
                    && effective_confirmed(view, &self.confirmed, &target) == Some(raw)
                {
                    self.generation = self.generation.wrapping_add(1);
                    self.pending = None;
                    self.confirmed = Some((target, raw));
                } else {
                    self.generation = self.generation.wrapping_add(1);
                    self.pending = Some(PendingVolume {
                        target,
                        raw,
                        generation: self.generation,
                        retries: 0,
                    });
                }
                let busy = self.in_flight.is_some() || self.pending.is_some();
                let active = self
                    .pending
                    .as_ref()
                    .map(|p| p.target.clone())
                    .or_else(|| self.in_flight.as_ref().map(|(m, _)| m.target.clone()));
                publish_status(view, active, busy, &self.confirmed, None);
            }
            VolumeCmd::Cancel => {
                self.generation = self.generation.wrapping_add(1);
                self.pending = None;
                self.confirmed = None;
                self.last_target = None;
                publish_status(view, None, false, &self.confirmed, None);
            }
            VolumeCmd::ClusterSync { active, volume_raw } => {
                let target_changed = active.as_deref() != self.last_target.as_deref();
                let target_locked = active
                    .as_deref()
                    .is_some_and(|id| !target_allows_volume(view, id));
                if target_changed || target_locked {
                    self.generation = self.generation.wrapping_add(1);
                    self.pending = None;
                    self.confirmed = None;
                    self.last_target = if target_locked { None } else { active };
                    publish_status(view, None, false, &self.confirmed, None);
                } else if self.in_flight.is_none() && self.pending.is_none() {
                    self.confirmed = active.zip(volume_raw);
                    publish_status(view, None, false, &self.confirmed, None);
                }
            }
        }
    }

    fn drain(&mut self, rx: &mut UnboundedReceiver<VolumeCmd>, view: &watch::Sender<ConnectState>) {
        while let Ok(cmd) = rx.try_recv() {
            self.apply_cmd(view, cmd);
        }
    }
}

/// Runs the dedicated single-in-flight, single-slot-coalescing volume dispatcher.
pub(crate) async fn run_volume_worker<S, F>(
    mut rx: UnboundedReceiver<VolumeCmd>,
    view: watch::Sender<ConnectState>,
    mut send: S,
) where
    S: FnMut(String, u32) -> F,
    F: Future<Output = VolumeOutcome>,
{
    let mut state = WorkerState::<F>::new();

    loop {
        // Coalesce any already-queued volume updates or cancellations before dispatching.
        state.drain(&mut rx, &view);

        if state.in_flight.is_none() {
            let ready = state
                .retry_at
                .is_none_or(|at| tokio::time::Instant::now() >= at);
            if ready {
                state.retry_at = None;
                if let Some(next) = state.pending.take() {
                    if !target_allows_volume(&view, &next.target) {
                        publish_status(&view, None, false, &state.confirmed, None);
                    } else if effective_confirmed(&view, &state.confirmed, &next.target)
                        == Some(next.raw)
                    {
                        state.confirmed = Some((next.target, next.raw));
                        publish_status(&view, None, false, &state.confirmed, None);
                    } else {
                        let target = next.target.clone();
                        let fut = Box::pin(send(next.target.clone(), next.raw));
                        state.in_flight = Some((
                            InFlightMeta {
                                target: next.target,
                                raw: next.raw,
                                generation: next.generation,
                                retries: next.retries,
                            },
                            fut,
                        ));
                        publish_status(&view, Some(target), true, &state.confirmed, None);
                    }
                }
            }
        }

        let cmd = match state.in_flight.as_mut() {
            Some((_, fut)) => {
                tokio::select! {
                    biased;
                    cmd = rx.recv() => cmd,
                    outcome = fut.as_mut() => {
                        let (meta, _) = state.in_flight.take().unwrap();
                        // Apply any queued supersede/cancel before handling the finished response.
                        state.drain(&mut rx, &view);
                        let is_current = meta.generation == state.generation
                            && target_allows_volume(&view, &meta.target);
                        let mut failure = None;
                        match outcome {
                            VolumeOutcome::Ok => {
                                if is_current {
                                    state.confirmed = Some((meta.target.clone(), meta.raw));
                                    optimistic_volume(&view, &meta.target, meta.raw);
                                }
                            }
                            VolumeOutcome::Unsupported => {
                                if is_current {
                                    state.pending = None;
                                    failure = Some(true);
                                }
                            }
                            VolumeOutcome::RateLimited(delay) => {
                                let deadline = tokio::time::Instant::now() + delay;
                                state.retry_at = Some(
                                    state.retry_at.map_or(deadline, |prev| prev.max(deadline)),
                                );
                                if is_current {
                                    if meta.retries < MAX_RATE_LIMIT_RETRIES {
                                        state.pending = Some(PendingVolume {
                                            target: meta.target,
                                            raw: meta.raw,
                                            generation: meta.generation,
                                            retries: meta.retries + 1,
                                        });
                                    } else {
                                        set_error(&view, "Rate limited");
                                        failure = Some(false);
                                    }
                                }
                            }
                            VolumeOutcome::Error(err) => {
                                if is_current {
                                    set_error(&view, err);
                                    failure = Some(false);
                                }
                            }
                        }
                        let active_target = state.pending.as_ref().map(|p| p.target.clone());
                        let busy = state.pending.is_some();
                        publish_status(&view, active_target, busy, &state.confirmed, failure);
                        continue;
                    }
                }
            }
            None => match (state.pending.as_ref(), state.retry_at) {
                (Some(_), Some(deadline)) => {
                    tokio::select! {
                        biased;
                        cmd = rx.recv() => cmd,
                        _ = tokio::time::sleep_until(deadline) => {
                            state.retry_at = None;
                            continue;
                        }
                    }
                }
                _ => rx.recv().await,
            },
        };

        let Some(cmd) = cmd else {
            break;
        };
        state.apply_cmd(&view, cmd);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connect::{ClusterView, DeviceView};
    use std::sync::{Arc, Mutex};
    use tokio::sync::{mpsc, oneshot};

    fn state_with_devices(active: &str, volumes: &[(&str, u32)]) -> watch::Sender<ConnectState> {
        let devices = volumes
            .iter()
            .map(|(id, raw)| DeviceView {
                id: (*id).into(),
                name: (*id).into(),
                volume_raw: *raw,
                is_active: *id == active,
                can_be_controlled: true,
                ..Default::default()
            })
            .collect();
        let (tx, _) = watch::channel(ConnectState {
            enabled: true,
            connected: true,
            cluster: Some(ClusterView {
                active_device_id: active.into(),
                devices,
                ..Default::default()
            }),
            ..Default::default()
        });
        tx
    }

    fn switch_active_device(view: &watch::Sender<ConnectState>, active: &str) {
        view.send_modify(|s| {
            if let Some(c) = s.cluster.as_mut() {
                c.active_device_id = active.into();
                for d in &mut c.devices {
                    d.is_active = d.id == active;
                }
            }
        });
    }

    #[test]
    fn single_slider_change_and_release_sends_once_over_60fps_window() {
        let mut slot = None;
        let status = VolumeStatus::default();
        let initial = Some(raw_volume(0.50));
        RemoteVolume::update(&mut slot, "speaker".into(), 0.35, 0.0, true, initial, &status);

        let mut sent = Vec::new();
        for frame in 0..=90 {
            let now = frame as f64 / 60.0;
            if frame == 1 {
                RemoteVolume::release(&mut slot, "speaker", 0.35, now);
            }
            if let PollAction::Send { target, raw } =
                RemoteVolume::poll(&mut slot, now, Some("speaker"), false, &status)
            {
                sent.push((frame, target, raw));
            }
        }
        assert_eq!(sent, vec![(0, "speaker".into(), raw_volume(0.35))]);
        assert!(slot.is_none(), "optimistic hold should expire after 1.2s when idle");
    }

    #[test]
    fn unchanged_effective_volume_does_not_send() {
        let mut slot = None;
        let status = VolumeStatus::default();
        let initial = Some(raw_volume(0.35));
        RemoteVolume::update(&mut slot, "speaker".into(), 0.35, 0.0, true, initial, &status);
        assert_eq!(
            RemoteVolume::poll(&mut slot, 0.0, Some("speaker"), false, &status),
            PollAction::None
        );
        RemoteVolume::release(&mut slot, "speaker", 0.35, 0.02);
        assert_eq!(
            RemoteVolume::poll(&mut slot, 0.02, Some("speaker"), false, &status),
            PollAction::None
        );
        assert_eq!(
            RemoteVolume::apply_direct(&mut slot, "speaker".into(), 0.35, initial, &status),
            None
        );
    }

    #[test]
    fn drag_throttles_to_100ms_and_release_at_30ms_flushes_immediately() {
        let mut slot = None;
        let status = VolumeStatus::default();
        let initial = Some(raw_volume(0.50));

        // Initial drag sends immediately at t=0.
        RemoteVolume::update(&mut slot, "speaker".into(), 0.30, 0.0, true, initial, &status);
        assert_eq!(
            RemoteVolume::poll(&mut slot, 0.0, Some("speaker"), false, &status),
            PollAction::Send { target: "speaker".into(), raw: raw_volume(0.30) }
        );

        // Changes inside the 100 ms interval are held back.
        RemoteVolume::update(&mut slot, "speaker".into(), 0.32, 0.02, true, initial, &status);
        assert!(matches!(
            RemoteVolume::poll(&mut slot, 0.02, Some("speaker"), false, &status),
            PollAction::Wait(_)
        ));
        RemoteVolume::update(&mut slot, "speaker".into(), 0.35, 0.025, true, initial, &status);
        assert!(matches!(
            RemoteVolume::poll(&mut slot, 0.025, Some("speaker"), false, &status),
            PollAction::Wait(_)
        ));

        // Releasing 30 ms after the previous send flushes the final value immediately.
        RemoteVolume::release(&mut slot, "speaker", 0.35, 0.030);
        assert_eq!(
            RemoteVolume::poll(&mut slot, 0.030, Some("speaker"), false, &status),
            PollAction::Send { target: "speaker".into(), raw: raw_volume(0.35) }
        );

        // A second release or subsequent frames do not duplicate the sent value.
        RemoteVolume::release(&mut slot, "speaker", 0.35, 0.040);
        assert_eq!(
            RemoteVolume::poll(&mut slot, 0.040, Some("speaker"), false, &status),
            PollAction::None
        );

        // During a sustained drag, updates go out at most once every 100 ms with the latest value.
        RemoteVolume::update(&mut slot, "speaker".into(), 0.40, 0.050, true, initial, &status);
        assert!(matches!(
            RemoteVolume::poll(&mut slot, 0.050, Some("speaker"), false, &status),
            PollAction::Wait(_)
        ));
        RemoteVolume::update(&mut slot, "speaker".into(), 0.45, 0.090, true, initial, &status);
        assert!(matches!(
            RemoteVolume::poll(&mut slot, 0.090, Some("speaker"), false, &status),
            PollAction::Wait(_)
        ));
        assert_eq!(
            RemoteVolume::poll(&mut slot, 0.130, Some("speaker"), false, &status),
            PollAction::Send { target: "speaker".into(), raw: raw_volume(0.45) }
        );
    }

    #[test]
    fn failed_delivery_retains_final_intent_for_release_retry() {
        let mut slot = None;
        let mut status = VolumeStatus {
            confirmed: Some(("speaker".into(), raw_volume(0.50))),
            ..Default::default()
        };
        RemoteVolume::update(&mut slot, "speaker".into(), 0.35, 0.0, true, None, &status);
        assert_eq!(
            RemoteVolume::poll(&mut slot, 0.0, Some("speaker"), false, &status),
            PollAction::Send { target: "speaker".into(), raw: raw_volume(0.35) }
        );

        // Worker reports delivery failure (confirmed stays at 50%).
        status.failure_seq = 1;
        assert_eq!(
            RemoteVolume::poll(&mut slot, 0.02, Some("speaker"), false, &status),
            PollAction::None
        );
        // Optimistic value retains 35% intent while held.
        assert_eq!(slot.as_ref().map(|rv| rv.value), Some(0.35));

        // Releasing at the same 35% resends because 35% was never confirmed.
        RemoteVolume::release(&mut slot, "speaker", 0.35, 0.03);
        assert_eq!(
            RemoteVolume::poll(&mut slot, 0.03, Some("speaker"), false, &status),
            PollAction::Send { target: "speaker".into(), raw: raw_volume(0.35) }
        );
    }

    #[test]
    fn mute_after_slider_change_never_resends_stale_volume() {
        let mut slot = None;
        let status = VolumeStatus::default();
        let initial = Some(raw_volume(0.50));
        RemoteVolume::update(&mut slot, "speaker".into(), 0.35, 0.0, true, initial, &status);
        assert_eq!(
            RemoteVolume::poll(&mut slot, 0.0, Some("speaker"), false, &status),
            PollAction::Send { target: "speaker".into(), raw: raw_volume(0.35) }
        );
        RemoteVolume::release(&mut slot, "speaker", 0.35, 0.016);
        assert_eq!(
            RemoteVolume::poll(&mut slot, 0.016, Some("speaker"), false, &status),
            PollAction::None
        );

        // User mutes at 200 ms.
        assert_eq!(
            RemoteVolume::apply_direct(&mut slot, "speaker".into(), 0.0, initial, &status),
            Some(0)
        );
        assert_eq!(slot.as_ref().map(|rv| rv.value), Some(0.0));

        // Subsequent frames (including 217 ms) must not send 35% or duplicate 0%.
        for frame in 13..=90 {
            let now = frame as f64 / 60.0;
            assert_eq!(
                RemoteVolume::poll(&mut slot, now, Some("speaker"), false, &status),
                PollAction::None
            );
        }
    }

    #[test]
    fn device_switch_cancels_pending_slider_update() {
        let mut slot = None;
        let status = VolumeStatus::default();
        RemoteVolume::update(
            &mut slot,
            "speaker-a".into(),
            0.35,
            0.0,
            true,
            Some(raw_volume(0.50)),
            &status,
        );
        assert_eq!(
            RemoteVolume::poll(&mut slot, 0.0, Some("speaker-b"), false, &status),
            PollAction::Cancel
        );
        assert!(slot.is_none());
    }

    #[test]
    fn parse_retry_after_handles_seconds_http_date_and_fallback() {
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        assert_eq!(parse_retry_after(Some("2"), now), Duration::from_secs(2));
        assert_eq!(parse_retry_after(Some(" 0 "), now), Duration::ZERO);
        assert_eq!(parse_retry_after(Some("9999"), now), MAX_RETRY_AFTER);
        assert_eq!(parse_retry_after(None, now), DEFAULT_RETRY_AFTER);
        assert_eq!(parse_retry_after(Some("not-a-date"), now), DEFAULT_RETRY_AFTER);
        // 2027-01-15 08:00:05 GMT == UNIX 1_800_000_005
        let five_secs_later = parse_retry_after(Some("Fri, 15 Jan 2027 08:00:05 GMT"), now);
        assert_eq!(five_secs_later, Duration::from_secs(5));
        let in_past = parse_retry_after(Some("Fri, 15 Jan 2027 07:59:55 GMT"), now);
        assert_eq!(in_past, Duration::ZERO);
    }

    #[tokio::test]
    async fn slow_receiver_coalesces_queued_updates_and_honors_429_retry_after() {
        let view = state_with_devices("speaker", &[("speaker", raw_volume(0.50))]);
        let (tx, rx) = mpsc::unbounded_channel();

        let sent = Arc::new(Mutex::new(Vec::<(String, u32, tokio::time::Instant)>::new()));
        let sent_cb = sent.clone();
        let (first_started_tx, first_started_rx) = oneshot::channel();
        let (first_release_tx, first_release_rx) = oneshot::channel();
        let first_started = Arc::new(Mutex::new(Some(first_started_tx)));
        let first_release = Arc::new(Mutex::new(Some(first_release_rx)));
        let attempt = Arc::new(Mutex::new(0usize));

        let worker = tokio::spawn(run_volume_worker(rx, view.clone(), move |target, raw| {
            let sent_cb = sent_cb.clone();
            let first_started = first_started.clone();
            let first_release = first_release.clone();
            let attempt = attempt.clone();
            async move {
                let n = {
                    let mut a = attempt.lock().unwrap();
                    *a += 1;
                    *a
                };
                sent_cb
                    .lock()
                    .unwrap()
                    .push((target, raw, tokio::time::Instant::now()));
                match n {
                    1 => {
                        let started = first_started.lock().unwrap().take();
                        if let Some(tx) = started {
                            let _ = tx.send(());
                        }
                        let release = first_release.lock().unwrap().take();
                        if let Some(rx) = release {
                            let _ = rx.await;
                        }
                        VolumeOutcome::Ok
                    }
                    2 => VolumeOutcome::RateLimited(Duration::from_millis(200)),
                    _ => VolumeOutcome::Ok,
                }
            }
        }));

        // First send (30%) enters flight against a slow receiver.
        tx.send(VolumeCmd::Set { target: "speaker".into(), raw: raw_volume(0.30) })
            .unwrap();
        first_started_rx.await.unwrap();

        // While 30% is in flight, queue intermediate 35% and final 45%.
        // Intermediate 35% must be replaced by 45% and never replayed.
        tx.send(VolumeCmd::Set { target: "speaker".into(), raw: raw_volume(0.35) })
            .unwrap();
        tx.send(VolumeCmd::Set { target: "speaker".into(), raw: raw_volume(0.45) })
            .unwrap();
        // Release the slow 30% response; because it is stale, it must not restore 30%.
        first_release_tx.send(()).unwrap();

        // Wait for 45% attempt (gets 429 Retry-After 200ms) and its successful retry.
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if sent.lock().unwrap().len() >= 3
                    && view
                        .borrow()
                        .cluster
                        .as_ref()
                        .unwrap()
                        .device("speaker")
                        .unwrap()
                        .volume_raw
                        == raw_volume(0.45)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("retried final volume should confirm");

        let log = sent.lock().unwrap().clone();
        assert_eq!(log.len(), 3);
        assert_eq!(log[0].1, raw_volume(0.30));
        assert_eq!(log[1].1, raw_volume(0.45), "intermediate 35% must not be sent");
        assert_eq!(log[2].1, raw_volume(0.45));
        assert!(
            log[2].2.saturating_duration_since(log[1].2) >= Duration::from_millis(180),
            "retry must honor Retry-After wait"
        );
        assert_eq!(view.borrow().error, None);
        drop(tx);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn mute_and_device_switch_during_retry_wait_cancel_stale_retry_and_ignore_stale_response()
    {
        // Case 1: Mute during a 2-second 429 wait cancels the stale 35% retry.
        let view = state_with_devices(
            "speaker-a",
            &[
                ("speaker-a", raw_volume(0.50)),
                ("speaker-b", raw_volume(0.70)),
            ],
        );
        let (tx, rx) = mpsc::unbounded_channel();
        let sent = Arc::new(Mutex::new(Vec::<(String, u32, tokio::time::Instant)>::new()));
        let sent_cb = sent.clone();
        let (got_429_tx, got_429_rx) = oneshot::channel();
        let got_429 = Arc::new(Mutex::new(Some(got_429_tx)));
        let attempt = Arc::new(Mutex::new(0usize));

        let worker = tokio::spawn(run_volume_worker(rx, view.clone(), move |target, raw| {
            let sent_cb = sent_cb.clone();
            let got_429 = got_429.clone();
            let attempt = attempt.clone();
            async move {
                let n = {
                    let mut a = attempt.lock().unwrap();
                    *a += 1;
                    *a
                };
                sent_cb
                    .lock()
                    .unwrap()
                    .push((target, raw, tokio::time::Instant::now()));
                if n == 1 {
                    let tx = got_429.lock().unwrap().take();
                    if let Some(tx) = tx {
                        let _ = tx.send(());
                    }
                    VolumeOutcome::RateLimited(Duration::from_secs(2))
                } else {
                    VolumeOutcome::Ok
                }
            }
        }));

        // Send 35% -> receives 429 with 2s Retry-After.
        tx.send(VolumeCmd::Set { target: "speaker-a".into(), raw: raw_volume(0.35) })
            .unwrap();
        got_429_rx.await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(view.borrow().volume.busy);

        // Mute during the 2-second wait replaces the stale 35% retry with 0%.
        tx.send(VolumeCmd::Set { target: "speaker-a".into(), raw: 0 })
            .unwrap();
        // Still inside the 2s wait: nothing sent yet.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(sent.lock().unwrap().len(), 1);

        // After the 2s Retry-After wait, only mute (0%) is sent; 35% is never retried.
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if sent.lock().unwrap().len() >= 2
                    && view
                        .borrow()
                        .cluster
                        .as_ref()
                        .unwrap()
                        .device("speaker-a")
                        .unwrap()
                        .volume_raw
                        == 0
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("mute should be delivered after Retry-After");

        let log = sent.lock().unwrap().clone();
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].1, raw_volume(0.35));
        assert_eq!(log[1].1, 0);
        assert!(
            log[1].2.saturating_duration_since(log[0].2) >= Duration::from_millis(1900),
            "mute retry must honor 2s Retry-After"
        );
        drop(tx);
        worker.await.unwrap();

        // Case 2: Device switch during a 429 wait cancels the retry completely, and a stale
        // slow Ok response from the old device does not overwrite old or new target volume.
        let view = state_with_devices(
            "speaker-a",
            &[
                ("speaker-a", raw_volume(0.50)),
                ("speaker-b", raw_volume(0.70)),
            ],
        );
        let (tx, rx) = mpsc::unbounded_channel();
        let sent = Arc::new(Mutex::new(Vec::<(String, u32)>::new()));
        let sent_cb = sent.clone();
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let started = Arc::new(Mutex::new(Some(started_tx)));
        let release = Arc::new(Mutex::new(Some(release_rx)));
        let call = Arc::new(Mutex::new(0usize));

        let worker = tokio::spawn(run_volume_worker(rx, view.clone(), move |target, raw| {
            let sent_cb = sent_cb.clone();
            let started = started.clone();
            let release = release.clone();
            let call = call.clone();
            async move {
                let n = {
                    let mut c = call.lock().unwrap();
                    *c += 1;
                    *c
                };
                sent_cb.lock().unwrap().push((target, raw));
                if n == 1 {
                    VolumeOutcome::RateLimited(Duration::from_millis(150))
                } else {
                    let started_tx = started.lock().unwrap().take();
                    if let Some(tx) = started_tx {
                        let _ = tx.send(());
                    }
                    let release_rx = release.lock().unwrap().take();
                    if let Some(rx) = release_rx {
                        let _ = rx.await;
                    }
                    VolumeOutcome::Ok
                }
            }
        }));

        // First: 429 retry cancelled by switching to speaker-b.
        tx.send(VolumeCmd::Set { target: "speaker-a".into(), raw: raw_volume(0.35) })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        switch_active_device(&view, "speaker-b");
        tx.send(VolumeCmd::Cancel).unwrap();
        tokio::time::sleep(Duration::from_millis(220)).await;
        assert_eq!(
            sent.lock().unwrap().len(),
            1,
            "switching devices during 429 wait must cancel stale retry"
        );

        // Second: slow in-flight volume for speaker-b finishes after switching back to speaker-a.
        tx.send(VolumeCmd::Set { target: "speaker-b".into(), raw: raw_volume(0.20) })
            .unwrap();
        started_rx.await.unwrap();
        switch_active_device(&view, "speaker-a");
        tx.send(VolumeCmd::Cancel).unwrap();
        release_tx.send(()).unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            view.borrow()
                .cluster
                .as_ref()
                .unwrap()
                .device("speaker-b")
                .unwrap()
                .volume_raw,
            raw_volume(0.70),
            "stale response must not mutate old target volume"
        );
        assert_eq!(
            view.borrow()
                .cluster
                .as_ref()
                .unwrap()
                .device("speaker-a")
                .unwrap()
                .volume_raw,
            raw_volume(0.50),
            "stale response must not affect new target volume"
        );
        drop(tx);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn end_to_end_release_at_30ms_slow_receiver_429_retains_final_intent() {
        let view = state_with_devices("speaker", &[("speaker", raw_volume(0.50))]);
        let (tx, rx) = mpsc::unbounded_channel();
        let sent = Arc::new(Mutex::new(Vec::<(u32, tokio::time::Instant)>::new()));
        let sent_cb = sent.clone();
        let (first_started_tx, first_started_rx) = oneshot::channel();
        let (first_release_tx, first_release_rx) = oneshot::channel();
        let first_started = Arc::new(Mutex::new(Some(first_started_tx)));
        let first_release = Arc::new(Mutex::new(Some(first_release_rx)));
        let attempt = Arc::new(Mutex::new(0usize));

        let worker = tokio::spawn(run_volume_worker(rx, view.clone(), move |_target, raw| {
            let sent_cb = sent_cb.clone();
            let first_started = first_started.clone();
            let first_release = first_release.clone();
            let attempt = attempt.clone();
            async move {
                let n = {
                    let mut a = attempt.lock().unwrap();
                    *a += 1;
                    *a
                };
                sent_cb.lock().unwrap().push((raw, tokio::time::Instant::now()));
                match n {
                    1 => {
                        let started = first_started.lock().unwrap().take();
                        if let Some(tx) = started {
                            let _ = tx.send(());
                        }
                        let release = first_release.lock().unwrap().take();
                        if let Some(rx) = release {
                            let _ = rx.await;
                        }
                        VolumeOutcome::Ok
                    }
                    2 => VolumeOutcome::RateLimited(Duration::from_millis(200)),
                    _ => VolumeOutcome::Ok,
                }
            }
        }));

        let mut slot = None;
        let initial = Some(raw_volume(0.50));
        // t=0: drag to 30% -> sent immediately.
        RemoteVolume::update(
            &mut slot,
            "speaker".into(),
            0.30,
            0.0,
            true,
            initial,
            &view.borrow().volume,
        );
        if let PollAction::Send { target, raw } =
            RemoteVolume::poll(&mut slot, 0.0, Some("speaker"), false, &view.borrow().volume)
        {
            tx.send(VolumeCmd::Set { target, raw }).unwrap();
        }
        first_started_rx.await.unwrap();

        // t=20ms: drag to 35% (held by 100ms throttle).
        RemoteVolume::update(
            &mut slot,
            "speaker".into(),
            0.35,
            0.020,
            true,
            initial,
            &view.borrow().volume,
        );
        assert!(matches!(
            RemoteVolume::poll(&mut slot, 0.020, Some("speaker"), false, &view.borrow().volume),
            PollAction::Wait(_)
        ));

        // t=30ms: release at 40% -> flushed immediately to worker while 30% is still in flight.
        RemoteVolume::update(
            &mut slot,
            "speaker".into(),
            0.40,
            0.030,
            false,
            initial,
            &view.borrow().volume,
        );
        if let PollAction::Send { target, raw } =
            RemoteVolume::poll(&mut slot, 0.030, Some("speaker"), false, &view.borrow().volume)
        {
            tx.send(VolumeCmd::Set { target, raw }).unwrap();
        } else {
            panic!("release at 30ms should immediately dispatch final volume");
        }

        // Release slow 30% response; worker drops stale 30%, sends 40% (gets 429), waits, retries 40%.
        first_release_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if !view.borrow().volume.busy
                    && view
                        .borrow()
                        .cluster
                        .as_ref()
                        .unwrap()
                        .device("speaker")
                        .unwrap()
                        .volume_raw
                        == raw_volume(0.40)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("final released volume 40% should survive 429 and confirm");

        // During the wait (even beyond 1.2s if busy), optimistic display holds; once idle > 1.2s it clears.
        assert_eq!(
            RemoteVolume::poll(&mut slot, 2.0, Some("speaker"), false, &view.borrow().volume),
            PollAction::None
        );
        assert!(slot.is_none());

        let log = sent.lock().unwrap().clone();
        assert_eq!(log.iter().map(|(r, _)| *r).collect::<Vec<_>>(), vec![
            raw_volume(0.30),
            raw_volume(0.40),
            raw_volume(0.40),
        ]);
        drop(tx);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn external_cluster_volume_update_allows_reapplying_previous_level() {
        let view = state_with_devices("speaker", &[("speaker", raw_volume(0.50))]);
        let (tx, rx) = mpsc::unbounded_channel();
        let sent = Arc::new(Mutex::new(Vec::<u32>::new()));
        let sent_cb = sent.clone();

        let worker = tokio::spawn(run_volume_worker(rx, view.clone(), move |_target, raw| {
            let sent_cb = sent_cb.clone();
            async move {
                sent_cb.lock().unwrap().push(raw);
                VolumeOutcome::Ok
            }
        }));

        tx.send(VolumeCmd::Set { target: "speaker".into(), raw: raw_volume(0.35) })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while sent.lock().unwrap().is_empty() || view.borrow().volume.busy {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        // Duplicate 35% is ignored while confirmed at 35%.
        tx.send(VolumeCmd::Set { target: "speaker".into(), raw: raw_volume(0.35) })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(sent.lock().unwrap().len(), 1);

        // Phone updates speaker volume to 80% via cluster push.
        view.send_modify(|s| {
            s.cluster.as_mut().unwrap().devices[0].volume_raw = raw_volume(0.80);
        });
        tx.send(VolumeCmd::ClusterSync {
            active: Some("speaker".into()),
            volume_raw: Some(raw_volume(0.80)),
        })
        .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Setting back to 35% must now send because cluster moved to 80%.
        tx.send(VolumeCmd::Set { target: "speaker".into(), raw: raw_volume(0.35) })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while sent.lock().unwrap().len() < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(*sent.lock().unwrap(), vec![raw_volume(0.35), raw_volume(0.35)]);
        drop(tx);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn repeated_429_stops_after_retry_limit_and_reports_error() {
        let view = state_with_devices("speaker", &[("speaker", raw_volume(0.50))]);
        let (tx, rx) = mpsc::unbounded_channel();
        let calls = Arc::new(Mutex::new(0usize));
        let calls_cb = calls.clone();

        let worker = tokio::spawn(run_volume_worker(rx, view.clone(), move |_target, _raw| {
            let calls_cb = calls_cb.clone();
            async move {
                *calls_cb.lock().unwrap() += 1;
                VolumeOutcome::RateLimited(Duration::from_millis(10))
            }
        }));

        tx.send(VolumeCmd::Set { target: "speaker".into(), raw: raw_volume(0.35) })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while view.borrow().volume.failure_seq == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("bounded 429 retries should terminate and report failure");

        assert_eq!(*calls.lock().unwrap(), usize::from(MAX_RATE_LIMIT_RETRIES) + 1);
        assert_eq!(view.borrow().error.as_deref(), Some("Rate limited"));
        assert!(!view.borrow().volume.busy);
        assert_eq!(
            view.borrow()
                .cluster
                .as_ref()
                .unwrap()
                .device("speaker")
                .unwrap()
                .volume_raw,
            raw_volume(0.50)
        );
        drop(tx);
        worker.await.unwrap();
    }
}
