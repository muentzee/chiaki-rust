//! ControllerHandle: `GamepadManager` (gilrs) + `DualSenseManager` (hidapi)
//! mit Poll-Threads → UiEvents; `active_controller_state()` für die Session.
//!
//! Beide Manager sind optional: schlägt gilrs/hidapi fehl (kein Gerät/
//! Treiber), läuft die UI ohne den jeweiligen Teil weiter.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use chiaki_core::controller::ControllerState;
use chiaki_input::{combine_states, DualSenseManager, GamepadEvent, GamepadManager};

use super::events::{UiEvent, UiEventSender};

/// Counts controller changes and wakes whoever waits for the next one.
#[derive(Default)]
struct ChangeSignal {
    count: Mutex<u64>,
    changed: Condvar,
}

impl ChangeSignal {
    fn notify(&self) {
        *self.count.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.changed.notify_all();
    }

    /// Waits until the count differs from `seen` (updated) or `timeout` is over.
    fn wait(&self, seen: &mut u64, timeout: Duration) {
        let count = self.count.lock().unwrap_or_else(|e| e.into_inner());
        let (count, _) = self
            .changed
            .wait_timeout_while(count, timeout, |count| *count == *seen)
            .unwrap_or_else(|e| e.into_inner());
        *seen = *count;
    }
}

/// Callback for the reader threads: signals every change at once, but passes
/// state updates on to the UI (which repaints for each) only every 50 ms.
fn forward_events(
    events: UiEventSender,
    signal: Arc<ChangeSignal>,
) -> impl Fn(GamepadEvent) + Send + Sync + 'static {
    let last_update: Mutex<Option<Instant>> = Mutex::new(None);
    move |ev| {
        signal.notify();
        if matches!(ev, GamepadEvent::StateUpdated { .. }) {
            let mut last = last_update.lock().unwrap_or_else(|e| e.into_inner());
            if last.is_some_and(|t| t.elapsed() < Duration::from_millis(50)) {
                return;
            }
            *last = Some(Instant::now());
        }
        events.send(UiEvent::Controller(ev));
    }
}

#[derive(Clone)]
pub struct ControllerHandle {
    signal: Arc<ChangeSignal>,
    gamepad: Arc<Mutex<Option<GamepadManager>>>,
    dualsense: Arc<Mutex<Option<DualSenseManager>>>,
    stop: Arc<AtomicBool>,
}

impl ControllerHandle {
    /// Startet beide Manager + Poll-Threads. Fehler werden geloggt und
    /// führen NICHT zum Fehler (UI bleibt lauffähig).
    /// `idle_interval_ms`: polling interval while no controller is connected.
    pub fn start(events: UiEventSender, idle_interval_ms: u64) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let signal = Arc::new(ChangeSignal::default());

        let gamepad = match GamepadManager::new() {
            Ok(m) => {
                // Callback läuft im Poll-Thread: Fn(GamepadEvent).
                let handle = m.spawn_poll_thread(
                    idle_interval_ms,
                    forward_events(events.clone(), Arc::clone(&signal)),
                );
                // JoinHandle droppen = Thread detachiert; Stop läuft über
                // stop_poll_thread() (der Thread hält seine eigenen Arc-Klone).
                std::mem::forget(handle);
                Some(m)
            }
            Err(err) => {
                tracing::warn!("GamepadManager nicht verfügbar: {err}");
                None
            }
        };

        let dualsense = match DualSenseManager::new() {
            Ok(m) => {
                let handle = m.spawn_read_thread(
                    idle_interval_ms,
                    forward_events(events, Arc::clone(&signal)),
                );
                std::mem::forget(handle);
                Some(m)
            }
            Err(err) => {
                tracing::warn!("DualSenseManager nicht verfügbar: {err}");
                None
            }
        };

        Self {
            signal,
            gamepad: Arc::new(Mutex::new(gamepad)),
            dualsense: Arc::new(Mutex::new(dualsense)),
            stop,
        }
    }

    /// Waits for the next controller change after `seen` (start with 0;
    /// updated), at most `timeout`.
    pub fn wait_change(&self, seen: &mut u64, timeout: Duration) {
        self.signal.wait(seen, timeout);
    }

    /// Geräteseite (UI: Controller-Liste).
    pub fn devices(&self) -> Vec<(chiaki_input::DeviceId, chiaki_input::GamepadDeviceInfo)> {
        let mut out = Vec::new();
        if let Some(gp) = self.gamepad.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            out.extend(gp.devices());
        }
        if let Some(ds) = self.dualsense.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            out.extend(ds.devices());
        }
        out
    }

    /// Kombinierter Controller-State aller Geräte (chiaki_input::combine_states).
    /// Für `Session::send_controller_state()`.
    pub fn active_controller_state(&self) -> ControllerState {
        let mut states = Vec::new();
        if let Some(gp) = self.gamepad.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            for (device, _) in gp.devices() {
                if let Some(state) = gp.state(&device) {
                    states.push(state);
                }
            }
        }
        if let Some(ds) = self.dualsense.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            for (device, _) in ds.devices() {
                if let Some(state) = ds.state(&device) {
                    states.push(state);
                }
            }
        }
        combine_states(&states)
    }

    // -- Session-Feedback (StreamView-Agent): dünne Durchleitungen an die
    // Manager — Port der controller->SetRumble/SetTriggerEffects-Aufrufe aus
    // streamsession.cpp. rein additiv, kein Bestandsverhalten geändert.

    /// Rumble für alle angeschlossenen Controller (CHIAKI_EVENT_RUMBLE).
    pub fn set_rumble(&self, left: u8, right: u8) {
        if let Some(gp) = self.gamepad.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            for (device, _) in gp.devices() {
                gp.set_rumble(&device, left, right, 120);
            }
        }
        if let Some(ds) = self.dualsense.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = ds.set_rumble(None, left, right);
        }
    }

    /// Adaptive-Trigger-Effekte (CHIAKI_EVENT_TRIGGER_EFFECTS, nur DualSense).
    pub fn set_trigger_effects(
        &self,
        type_left: u8,
        data_left: &[u8; 10],
        type_right: u8,
        data_right: &[u8; 10],
    ) {
        if let Some(ds) = self.dualsense.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = ds.set_trigger_effects(None, type_left, data_left, type_right, data_right);
        }
    }

    /// DualSense-Intensität (CHIAKI_EVENT_HAPTIC_INTENSITY).
    pub fn set_haptic_intensity(&self, intensity: u8) {
        if let Some(ds) = self.dualsense.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = ds.set_haptic_intensity(None, intensity);
        }
    }

    /// Effekte zurücksetzen (Session-Abbau wie im C++).
    pub fn clear_effects(&self) {
        if let Some(ds) = self.dualsense.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = ds.clear_effects(None);
        }
        self.set_rumble(0, 0);
    }

    /// Poll-Threads stoppen (App-Ende).
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(gp) = self.gamepad.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            gp.stop_poll_thread();
        }
        if let Some(ds) = self.dualsense.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            ds.stop_read_thread();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waiting_ends_with_a_change_or_the_timeout() {
        let signal = Arc::new(ChangeSignal::default());
        let mut seen = 0;
        signal.notify();
        let t0 = Instant::now();
        signal.wait(&mut seen, Duration::from_secs(10)); // changed before the wait
        assert_eq!(seen, 1);
        let other = Arc::clone(&signal);
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            other.notify();
        });
        signal.wait(&mut seen, Duration::from_secs(10));
        assert_eq!(seen, 2);
        assert!(t0.elapsed() < Duration::from_secs(5));
        thread.join().unwrap();
        signal.wait(&mut seen, Duration::from_millis(5));
        assert_eq!(seen, 2);
    }
}
