// SPDX-License-Identifier: LicenseRef-AGPL-3.0-only-OpenSSL
// Port von lib/src/feedbacksender.c + lib/include/chiaki/feedbacksender.h (chiaki-ng).
//
// Eigener Thread, der bei Controller-State-Änderungen (spätestens alle
// FEEDBACK_STATE_TIMEOUT_MAX_MS) das Feedback-State-Packet und History-Events
// (Touch-/Button-Kanten) an die Konsole sendet.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{Builder, JoinHandle};
use std::time::{Duration, Instant};

use super::controller::{ANALOG_BUTTON_L2, ANALOG_BUTTON_R2, BUTTONS_COUNT, ControllerState};
use super::error::{ChiakiError, ChiakiResult};
use super::feedback::{FeedbackHistoryBuffer, FeedbackHistoryEvent, FeedbackState};
use super::takion::Takion;
use super::time::now_ms;

/// Minimum time to wait between sending 2 packets
/// (im C derzeit ungenutzt — "TODO: FEEDBACK_STATE_TIMEOUT_MIN_MS")
#[allow(dead_code)]
const FEEDBACK_STATE_TIMEOUT_MIN_MS: u64 = 8;
/// Maximum time to wait between sending 2 packets
const FEEDBACK_STATE_TIMEOUT_MAX_MS: u64 = 200;

/// `FEEDBACK_HISTORY_BUFFER_SIZE`
const FEEDBACK_HISTORY_BUFFER_SIZE: usize = 0x10;
/// `FEEDBACK_HISTORY_RESEND_EVENT_COUNT` — so viele Events werden nach einem
/// Flush für die erneute Übertragung zurückbehalten.
/// Analog L2/R2 produce one event per value change, so with only 4 a button release
/// could drop out of the window within one or two packets (chiaki-ng bfbb2968).
const FEEDBACK_HISTORY_RESEND_EVENT_COUNT: usize = 0x8;

/// History packets are sent once over UDP without acknowledgement. If the packet with the
/// last change (typically a button release) is lost, the button stays held. So while nothing
/// new is queued, the newest packet is repeated with the same sequence number at these
/// offsets (ms after it was sent); the console ignores repeats it already has.
const FEEDBACK_HISTORY_TAIL_MS: [u64; 4] = [20, 50, 100, 200];

/// `CHIAKI_FEEDBACK_HISTORY_PACKET_BUF_SIZE`
pub const FEEDBACK_HISTORY_PACKET_BUF_SIZE: usize = 0x300;
/// `CHIAKI_FEEDBACK_HISTORY_PACKET_QUEUE_SIZE`
pub const FEEDBACK_HISTORY_PACKET_QUEUE_SIZE: usize = 0x40;

/// A formatted history packet. Every event takes the next sequence number and a packet
/// carries the number of its newest event; the console applies as many events as the number
/// moved, so a wrong number leaves buttons dead or stuck (chiaki-ng bc397a72).
#[derive(Clone)]
struct HistoryPacket {
    seq_num: u16,
    event_count: u8,
    payload: Vec<u8>,
}

/// The last history packet sent, for the tail resends.
struct SentHistoryPacket {
    packet: HistoryPacket,
    sent_ms: u64,
    resends: usize,
}

impl SentHistoryPacket {
    /// When the next tail resend is due, `None` once all are done.
    fn next_resend_ms(&self) -> Option<u64> {
        FEEDBACK_HISTORY_TAIL_MS.get(self.resends).map(|offset| self.sent_ms + offset)
    }
}

/// Mutex-geschützter Zustand des Senders.
struct FeedbackSenderInner {
    history_buf: FeedbackHistoryBuffer,
    history_packets: VecDeque<HistoryPacket>,
    history_last: Option<SentHistoryPacket>,
    /// Sequence number the next history event takes.
    history_seq_num: u16,

    should_stop: bool,
    controller_state_prev: ControllerState,
    controller_state_history_prev: ControllerState,
    controller_state: ControllerState,
    controller_state_changed: bool,
}

impl FeedbackSenderInner {
    fn new() -> Self {
        FeedbackSenderInner {
            history_buf: FeedbackHistoryBuffer::new(FEEDBACK_HISTORY_BUFFER_SIZE),
            history_packets: VecDeque::with_capacity(FEEDBACK_HISTORY_PACKET_QUEUE_SIZE),
            history_last: None,
            history_seq_num: 0,
            should_stop: false,
            controller_state_prev: ControllerState::default(),
            controller_state_history_prev: ControllerState::default(),
            controller_state: ControllerState::default(),
            controller_state_changed: false,
        }
    }

    /// Adds an event and queues a packet for it. The console applies only one new event per
    /// packet, so every event needs a packet of its own (chiaki-ng 4382c1c7).
    fn push_history_event(&mut self, event: FeedbackHistoryEvent) {
        self.history_buf.push(event);
        let seq_num = self.history_seq_num;
        self.history_seq_num = seq_num.wrapping_add(1);

        let mut buf = [0u8; FEEDBACK_HISTORY_PACKET_BUF_SIZE];
        let Ok(size) = self.history_buf.format(&mut buf) else {
            tracing::error!("Feedback Sender failed to format history buffer");
            return;
        };
        if self.history_packets.len() >= FEEDBACK_HISTORY_PACKET_QUEUE_SIZE {
            // Dropping the oldest keeps the numbering: later packets still carry its events.
            self.history_packets.pop_front();
            tracing::warn!("Feedback Sender history packet queue overflow");
        }
        self.history_packets.push_back(HistoryPacket {
            seq_num,
            event_count: self.history_buf.len() as u8,
            payload: buf[..size].to_vec(),
        });
        self.history_buf.truncate_len(FEEDBACK_HISTORY_RESEND_EVENT_COUNT);
    }

    /// The history packet to send at `now`: the next queued one, else a due tail resend.
    fn next_history_packet(&mut self, now: u64) -> Option<HistoryPacket> {
        if let Some(packet) = self.history_packets.pop_front() {
            self.history_last = Some(SentHistoryPacket {
                packet: packet.clone(),
                sent_ms: now,
                resends: 0,
            });
            return Some(packet);
        }
        let last = self.history_last.as_mut()?;
        if now < last.next_resend_ms()? {
            return None;
        }
        last.resends += 1;
        Some(last.packet.clone())
    }
}

/// Zwischen Threads geteilter Teil des Senders (C: struct-Felder + Pointer).
struct Shared {
    takion: Arc<Takion>,
    state_mutex: Mutex<FeedbackSenderInner>,
    state_cond: Condvar,
    /// Wird beim Senden außerhalb der Sperre gelesen/inkrementiert — daher Atomic.
    state_seq_num: AtomicU16,
}

/// Port von `ChiakiFeedbackSender`.
pub struct FeedbackSender {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

/// Port von `controller_state_equals_for_feedback_state()` (feedbacksender.c):
/// vergleicht nur die Felder, die ins FeedbackState-Paket eingehen.
fn controller_state_equals_for_feedback_state(a: &ControllerState, b: &ControllerState) -> bool {
    let eps = 0.0000001f32;
    macro_rules! checkf {
        ($n:ident) => {
            if a.$n < b.$n - eps || a.$n > b.$n + eps {
                return false;
            }
        };
    }
    a.left_x == b.left_x
        && a.left_y == b.left_y
        && a.right_x == b.right_x
        && a.right_y == b.right_y
        && {
            checkf!(gyro_x);
            checkf!(gyro_y);
            checkf!(gyro_z);
            checkf!(accel_x);
            checkf!(accel_y);
            checkf!(accel_z);
            checkf!(orient_x);
            checkf!(orient_y);
            checkf!(orient_z);
            checkf!(orient_w);
            true
        }
}

/// Events for the change from `prev` to `now`, in the order a real controller produces them:
/// button releases, touch changes, button presses, analog triggers. Releases go first so a
/// finger never lifts off the touchpad while its click is still held (chiaki-ng 4382c1c7).
fn history_events(prev: &ControllerState, now: &ControllerState) -> Vec<FeedbackHistoryEvent> {
    let mut events = Vec::new();

    push_button_events(&mut events, prev, now, false);

    for (prev, now) in prev.touches.iter().zip(&now.touches) {
        let (down, touch) = if prev.id != now.id && prev.id >= 0 {
            (false, prev)
        } else if now.id >= 0 && (prev.id != now.id || prev.x != now.x || prev.y != now.y) {
            (true, now)
        } else {
            continue;
        };
        let mut event = FeedbackHistoryEvent::default();
        event.set_touchpad(down, touch.id as u8, touch.x, touch.y);
        events.push(event);
    }

    push_button_events(&mut events, prev, now, true);

    if prev.l2_state != now.l2_state {
        push_button_event(&mut events, ANALOG_BUTTON_L2 as u64, now.l2_state);
    }
    if prev.r2_state != now.r2_state {
        push_button_event(&mut events, ANALOG_BUTTON_R2 as u64, now.r2_state);
    }
    events
}

fn push_button_events(
    events: &mut Vec<FeedbackHistoryEvent>,
    prev: &ControllerState,
    now: &ControllerState,
    pressed: bool,
) {
    for i in 0..BUTTONS_COUNT {
        let button = 1u64 << i;
        let is_down = now.buttons as u64 & button != 0;
        if (prev.buttons as u64 & button != 0) != is_down && is_down == pressed {
            push_button_event(events, button, if is_down { 0xff } else { 0 });
        }
    }
}

fn push_button_event(events: &mut Vec<FeedbackHistoryEvent>, button: u64, state: u8) {
    let mut event = FeedbackHistoryEvent::default();
    match event.set_button(button, state) {
        Ok(()) => events.push(event),
        Err(_) => tracing::error!(
            "Feedback Sender failed to format button history event for button id {button}"
        ),
    }
}

/// Port von `feedback_sender_thread_func()`.
fn feedback_sender_thread_func(shared: &Shared) {
    let mut inner = lock(&shared.state_mutex);

    let mut last_feedback_state_ms = now_ms();
    loop {
        if inner.history_packets.is_empty() {
            let now = now_ms();
            let mut next_timeout = FEEDBACK_STATE_TIMEOUT_MAX_MS;
            if now.wrapping_sub(last_feedback_state_ms) < FEEDBACK_STATE_TIMEOUT_MAX_MS {
                next_timeout = FEEDBACK_STATE_TIMEOUT_MAX_MS - (now - last_feedback_state_ms);
            }
            // wake up in time for the next tail resend of the last history packet
            if let Some(due) = inner.history_last.as_ref().and_then(|last| last.next_resend_ms()) {
                next_timeout = next_timeout.min(due.saturating_sub(now));
            }

            // chiaki_cond_timedwait_pred(pred: should_stop || controller_state_changed):
            // kehrt bei erfüllter Prädikatsbedingung ("SUCCESS") oder Timeout zurück.
            let deadline = Instant::now() + Duration::from_millis(next_timeout);
            loop {
                if inner.should_stop || inner.controller_state_changed {
                    break; // "SUCCESS"
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break; // "TIMEOUT" — wird wie im C toleriert
                }
                let (guard, _wait_result) = shared
                    .state_cond
                    .wait_timeout(inner, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                inner = guard;
            }
        }

        if inner.should_stop {
            break;
        }

        let now = now_ms();
        let mut send_feedback_state = now - last_feedback_state_ms >= FEEDBACK_STATE_TIMEOUT_MAX_MS;
        let state_now = inner.controller_state;

        if inner.controller_state_changed {
            // TODO: FEEDBACK_STATE_TIMEOUT_MIN_MS (so auch im C)
            inner.controller_state_changed = false;
            send_feedback_state = true;

            // don't need to send feedback state if nothing relevant changed
            if controller_state_equals_for_feedback_state(&state_now, &inner.controller_state_prev) {
                send_feedback_state = false;
            }
        } // else: timeout

        let history_packet = inner.next_history_packet(now);
        drop(inner);

        if send_feedback_state {
            feedback_sender_send_state(shared, &state_now);
        }

        if let Some(packet) = history_packet {
            feedback_sender_send_history_packet(shared, &packet);
        }

        inner = lock(&shared.state_mutex);
        if send_feedback_state {
            inner.controller_state_prev = state_now;
            last_feedback_state_ms = now_ms();
        }
    }

    drop(inner);
}

/// Port von `feedback_sender_send_state()`.
fn feedback_sender_send_state(shared: &Shared, state: &ControllerState) {
    let feedback_state = FeedbackState {
        left_x: state.left_x,
        left_y: state.left_y,
        right_x: state.right_x,
        right_y: state.right_y,
        gyro_x: state.gyro_x,
        gyro_y: state.gyro_y,
        gyro_z: state.gyro_z,
        accel_x: state.accel_x,
        accel_y: state.accel_y,
        accel_z: state.accel_z,
        orient_x: state.orient_x,
        orient_y: state.orient_y,
        orient_z: state.orient_z,
        orient_w: state.orient_w,
    };

    let seq_num = shared.state_seq_num.fetch_add(1, Ordering::Relaxed);
    if shared.takion.send_feedback_state(seq_num, &feedback_state).is_err() {
        tracing::error!("FeedbackSender failed to send Feedback State");
    }
}

/// Port von `feedback_sender_send_history_packet()`.
fn feedback_sender_send_history_packet(shared: &Shared, packet: &HistoryPacket) {
    if let Err(e) = shared.takion.send_feedback_history(
        packet.seq_num,
        packet.event_count,
        &packet.payload,
    ) {
        tracing::warn!("FeedbackSender failed to send Feedback History: {e}");
    }
}

fn lock(mutex: &Mutex<FeedbackSenderInner>) -> std::sync::MutexGuard<'_, FeedbackSenderInner> {
    // Poisoned Mutex: Zustand bleibt strukturell konsistent.
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl FeedbackSender {
    /// Port von `chiaki_feedback_sender_init()`.
    ///
    /// `takion` als `Arc<Takion>` (C: zeigergeteilter `ChiakiTakion*`).
    pub fn new(takion: Arc<Takion>) -> ChiakiResult<FeedbackSender> {
        let shared = Arc::new(Shared {
            takion,
            state_mutex: Mutex::new(FeedbackSenderInner::new()),
            state_cond: Condvar::new(),
            state_seq_num: AtomicU16::new(0),
        });

        let thread_shared = Arc::clone(&shared);
        let thread = Builder::new()
            .name("Chiaki Feedback Sender".to_string())
            .spawn(move || feedback_sender_thread_func(&thread_shared))
            .map_err(|e| {
                tracing::error!("FeedbackSender: thread create failed: {e}");
                ChiakiError::Thread
            })?;

        Ok(FeedbackSender {
            shared,
            thread: Some(thread),
        })
    }

    /// Port von `chiaki_feedback_sender_set_controller_state()`.
    ///
    /// Gleicher State -> No-op (kein History-Record, kein Wecken).
    pub fn set_controller_state(&self, state: &ControllerState) -> ChiakiResult<()> {
        let mut inner = lock(&self.shared.state_mutex);

        if inner.controller_state.equals(state) {
            return Ok(());
        }

        let events = history_events(&inner.controller_state_history_prev, state);
        inner.controller_state = *state;
        for event in events {
            inner.push_history_event(event);
        }
        inner.controller_state_history_prev = *state;
        inner.controller_state_changed = true;

        drop(inner);
        self.shared.state_cond.notify_all();

        Ok(())
    }

    /// Fortlaufende Feedback-State-Sequenznummer (Statistik/Test).
    pub fn state_seq_num(&self) -> u16 {
        self.shared.state_seq_num.load(Ordering::Relaxed)
    }
}

impl Drop for FeedbackSender {
    /// Port von `chiaki_feedback_sender_fini()`: stoppen und Thread joinen.
    fn drop(&mut self) {
        {
            let mut inner = lock(&self.shared.state_mutex);
            inner.should_stop = true;
        }
        self.shared.state_cond.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::{
        BUTTON_CROSS, BUTTON_DPAD_UP, BUTTON_PS, BUTTON_TOUCHPAD,
    };

    fn idle() -> ControllerState {
        ControllerState::default()
    }

    fn record_history(
        history: &mut FeedbackHistoryBuffer,
        prev: &ControllerState,
        now: &ControllerState,
    ) -> bool {
        let events = history_events(prev, now);
        let any = !events.is_empty();
        events.into_iter().for_each(|event| history.push(event));
        any
    }

    fn event_bytes(history: &FeedbackHistoryBuffer) -> Vec<u8> {
        let mut buf = [0u8; FEEDBACK_HISTORY_PACKET_BUF_SIZE];
        let n = history.format(&mut buf).unwrap();
        buf[..n].to_vec()
    }

    #[test]
    fn record_history_touch_down_up_and_move() {
        let prev = idle();
        let mut now = idle();
        let mut history = FeedbackHistoryBuffer::new(0x10);

        // Touch starten (id 0, Position 100/200)
        now.start_touch(100, 200);
        assert!(record_history(&mut history, &prev, &now));
        // neuestes Event zuerst: touch down
        assert_eq!(event_bytes(&history), vec![0xd0, 0x00, 0x06, 0x40, 0xc8]);

        // Bewegung auf (110, 220)
        now.set_touch_pos(0, 110, 220);
        assert!(record_history(&mut history, &prev, &now));
        // newest first: down(110,220), dann down(100,200)
        assert_eq!(
            event_bytes(&history),
            vec![
                0xd0, 0x00, 0x06, 0xe0, 0xdc, // (110, 220)
                0xd0, 0x00, 0x06, 0x40, 0xc8, // (100, 200)
            ]
        );

        // Touch lösen (prev = Bewegungs-State, now = idle)
        let moved = now;
        let up = idle();
        assert!(record_history(&mut history, &moved, &up));
        // prev hat id 0 >= 0 und ids unterscheiden sich -> touch up mit alten Koordinaten
        assert_eq!(event_bytes(&history)[..5], [0xc0, 0x00, 0x06, 0xe0, 0xdc]);
    }

    #[test]
    fn record_history_button_edges() {
        let mut history = FeedbackHistoryBuffer::new(0x10);
        let prev = idle();
        let mut now = idle();
        now.buttons = BUTTON_CROSS | BUTTON_PS;

        assert!(record_history(&mut history, &prev, &now));
        // newest first: PS-down (2 Byte), cross-down (3 Byte)
        assert_eq!(event_bytes(&history), vec![0x80, 0xae, 0x80, 0x88, 0xff]);

        // Keine Änderung -> kein Event
        assert!(!record_history(&mut history, &now, &now));
        assert_eq!(event_bytes(&history), vec![0x80, 0xae, 0x80, 0x88, 0xff]);

        // Cross wieder loslassen — prev ist (wie im Sender-Fluss: nach jedem
        // Flush wird controller_state_history_prev = controller_state) der
        // zuletzt gesendete State, nicht der initiale idle-State.
        let prev_state = now;
        now.buttons = BUTTON_PS;
        assert!(record_history(&mut history, &prev_state, &now));
        assert_eq!(event_bytes(&history)[..3], [0x80, 0x88, 0x00]);
    }

    #[test]
    fn record_history_dpad_3byte_touchpad_2byte() {
        let mut history = FeedbackHistoryBuffer::new(0x10);
        let prev = idle();
        let mut now = idle();
        now.buttons = BUTTON_DPAD_UP | BUTTON_TOUCHPAD;
        record_history(&mut history, &prev, &now);
        // newest first: touchpad-down (State im 2. Byte), dpad_up-down (State im 3. Byte)
        assert_eq!(event_bytes(&history), vec![0x80, 0xb1, 0x80, 0x80, 0xff]);
    }

    #[test]
    fn record_history_analog_triggers() {
        let mut history = FeedbackHistoryBuffer::new(0x10);
        let prev = idle();
        let mut now = idle();
        now.l2_state = 0x42;
        now.r2_state = 0xff;
        assert!(record_history(&mut history, &prev, &now));
        // newest first: R2, L2 (jeweils 3 Byte mit analogem Wert)
        assert_eq!(event_bytes(&history), vec![0x80, 0x87, 0xff, 0x80, 0x86, 0x42]);

        // L2-Wertänderung allein
        let mut now2 = now;
        now2.l2_state = 0x7f;
        assert!(record_history(&mut history, &now, &now2));
        assert_eq!(event_bytes(&history)[..3], [0x80, 0x86, 0x7f]);
    }

    fn change(inner: &mut FeedbackSenderInner, prev: &ControllerState, now: &ControllerState) {
        for event in history_events(prev, now) {
            inner.push_history_event(event);
        }
    }

    #[test]
    fn every_event_gets_its_own_numbered_packet() {
        let mut inner = FeedbackSenderInner::new();
        let mut now = idle();
        now.buttons = BUTTON_CROSS | BUTTON_PS;
        now.l2_state = 9;
        change(&mut inner, &idle(), &now);
        let sent: Vec<_> = inner
            .history_packets
            .iter()
            .map(|p| (p.seq_num, p.event_count, p.payload.len()))
            .collect();
        assert_eq!(sent, vec![(0, 1, 3), (1, 2, 5), (2, 3, 8)]);

        // later packets repeat a bounded window of older events
        for _ in 0..10 {
            change(&mut inner, &now, &idle());
            change(&mut inner, &idle(), &now);
        }
        let last = inner.history_packets.back().unwrap();
        assert_eq!(last.seq_num, 62);
        assert_eq!(last.event_count as usize, FEEDBACK_HISTORY_RESEND_EVENT_COUNT + 1);
    }

    #[test]
    fn queue_overflow_keeps_the_newest_packets() {
        let mut inner = FeedbackSenderInner::new();
        let mut now = idle();
        now.buttons = BUTTON_CROSS;
        for _ in 0..FEEDBACK_HISTORY_PACKET_QUEUE_SIZE {
            change(&mut inner, &idle(), &now);
            change(&mut inner, &now, &idle());
        }
        let count = FEEDBACK_HISTORY_PACKET_QUEUE_SIZE as u16;
        assert_eq!(inner.history_packets.len(), count as usize);
        assert_eq!(inner.history_packets.front().unwrap().seq_num, count);
        assert_eq!(inner.history_packets.back().unwrap().seq_num, 2 * count - 1);
    }

    #[test]
    fn last_packet_is_repeated_with_the_same_number() {
        let mut inner = FeedbackSenderInner::new();
        assert!(inner.next_history_packet(1000).is_none());
        let mut now = idle();
        now.buttons = BUTTON_CROSS;
        change(&mut inner, &idle(), &now);

        assert_eq!(inner.next_history_packet(1000).unwrap().seq_num, 0);
        assert!(inner.next_history_packet(1019).is_none());
        for due in [1020, 1050, 1100, 1200] {
            assert_eq!(inner.next_history_packet(due).unwrap().seq_num, 0, "at {due}");
            assert!(inner.next_history_packet(due).is_none());
        }
        assert!(inner.next_history_packet(5000).is_none());

        // a new packet restarts the schedule
        change(&mut inner, &now, &idle());
        assert_eq!(inner.next_history_packet(6000).unwrap().seq_num, 1);
        assert_eq!(inner.next_history_packet(6020).unwrap().seq_num, 1);
    }

    #[test]
    fn click_is_released_before_the_finger_lifts() {
        let mut prev = idle();
        prev.start_touch(100, 200);
        prev.buttons = BUTTON_TOUCHPAD;
        let events = history_events(&prev, &idle());
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].buf[0], 0x80); // button
        assert_eq!(events[1].buf[0], 0xc0); // touch up
    }

    #[test]
    fn state_equals_for_feedback_ignores_buttons() {
        // Buttons sind irrelevant fürs Feedback-State-Paket
        let mut b = idle();
        b.buttons = 0xffffffff;
        assert!(controller_state_equals_for_feedback_state(&idle(), &b));

        // Sticks zählen
        let mut c = idle();
        c.left_x = 5;
        assert!(!controller_state_equals_for_feedback_state(&idle(), &c));

        // Float-Epsilon wie im C
        let mut d = idle();
        d.gyro_z = idle().gyro_z + 0.0000001 * 2.0;
        assert!(!controller_state_equals_for_feedback_state(&idle(), &d));
        let mut e = idle();
        e.orient_w = idle().orient_w + 0.0000001 / 2.0;
        assert!(controller_state_equals_for_feedback_state(&idle(), &e));
    }

    #[test]
    fn constants_match_c_header() {
        assert_eq!(FEEDBACK_STATE_TIMEOUT_MIN_MS, 8);
        assert_eq!(FEEDBACK_STATE_TIMEOUT_MAX_MS, 200);
        assert_eq!(FEEDBACK_HISTORY_BUFFER_SIZE, 0x10);
        assert_eq!(FEEDBACK_HISTORY_RESEND_EVENT_COUNT, 0x8);
        assert_eq!(FEEDBACK_HISTORY_PACKET_BUF_SIZE, 0x300);
        assert_eq!(FEEDBACK_HISTORY_PACKET_QUEUE_SIZE, 0x40);
    }

    #[test]
    fn analog_button_ids_in_record_history() {
        // ANALOG_BUTTON_L2/R2 werden als eigene Events kodiert
        let mut history = FeedbackHistoryBuffer::new(0x10);
        let prev = idle();
        let mut now = idle();
        now.l2_state = 1;
        record_history(&mut history, &prev, &now);
        let mut ev = FeedbackHistoryEvent::default();
        ev.set_button(ANALOG_BUTTON_L2 as u64, 1).unwrap();
        assert_eq!(event_bytes(&history), ev.buf[..ev.len].to_vec());
    }
}
