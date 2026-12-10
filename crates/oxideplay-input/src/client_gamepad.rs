//! Client-side physical gamepad polling via `gilrs` with radial deadzone and delta suppression.

use crate::InputError;
use gilrs::{Axis, Button, EventType, Gamepad, GamepadId, Gilrs};
use oxideplay_proto::{gamepad_buttons, GamepadState, InputEvent, MAX_GAMEPAD_SLOTS};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tokio::sync::mpsc::Sender;
use tracing::{debug, info};

/// Default scaled radial deadzone for analog thumbsticks (`8%`).
pub const DEFAULT_STICK_DEADZONE: f32 = 0.08;
const POLL_INTERVAL: Duration = Duration::from_millis(8);

/// Applies a scaled radial deadzone to `(x, y)` in `[-1.0, 1.0]` and quantizes to Xbox 360 `i16`.
pub fn apply_stick_deadzone(x: f32, y: f32, deadzone: f32) -> (i16, i16) {
    if !x.is_finite() || !y.is_finite() {
        return (0, 0);
    }
    let dz = if deadzone.is_finite() {
        deadzone.clamp(0.0, 0.95)
    } else {
        DEFAULT_STICK_DEADZONE
    };
    let mag = (x * x + y * y).sqrt();
    if mag <= dz || mag < 1e-6 {
        return (0, 0);
    }
    let norm = ((mag - dz) / (1.0 - dz)).min(1.0);
    let scale = norm / mag;
    let nx = (x * scale).clamp(-1.0, 1.0);
    let ny = (y * scale).clamp(-1.0, 1.0);
    (
        (nx * 32767.0).round() as i16,
        (ny * 32767.0).round() as i16,
    )
}

/// Quantizes an analog trigger value in `[0.0, 1.0]` into `u8`.
pub fn axis_to_trigger(val: f32) -> u8 {
    if !val.is_finite() {
        return 0;
    }
    (val.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// RAII background thread reader polling up to 4 local physical controllers via `gilrs`.
pub struct ClientGamepadReader {
    running: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl ClientGamepadReader {
    /// Starts polling local physical gamepads and forwarding changed states to `event_tx`.
    pub fn start(event_tx: Sender<InputEvent>) -> Result<Self, InputError> {
        let running = Arc::new(AtomicBool::new(true));
        let worker_running = Arc::clone(&running);
        let (init_tx, init_rx) = std_mpsc::channel::<Result<(), InputError>>();

        let worker = thread::Builder::new()
            .name("oxideplay-gamepad".to_string())
            .spawn(move || {
                run_gamepad_loop(event_tx, worker_running, init_tx);
            })?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                running,
                worker: Some(worker),
            }),
            Ok(Err(err)) => {
                running.store(false, Ordering::Release);
                let _ = worker.join();
                Err(err)
            }
            Err(_) => {
                running.store(false, Ordering::Release);
                let _ = worker.join();
                Err(InputError::Gamepad(
                    "gamepad polling thread terminated during init".to_string(),
                ))
            }
        }
    }
}

impl Drop for ClientGamepadReader {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn run_gamepad_loop(
    event_tx: Sender<InputEvent>,
    running: Arc<AtomicBool>,
    init_tx: std_mpsc::Sender<Result<(), InputError>>,
) {
    let mut gilrs = match Gilrs::new() {
        Ok(g) => g,
        Err(err) => {
            let _ = init_tx.send(Err(InputError::Gamepad(format!("gilrs init: {err}"))));
            return;
        }
    };

    let initial_count = gilrs.gamepads().count();
    if initial_count > 0 {
        info!(count = initial_count, "Detected local gamepad(s) for streaming");
    } else {
        debug!("Client gamepad polling active (no controllers connected yet)");
    }
    let _ = init_tx.send(Ok(()));

    let max_slots = usize::from(MAX_GAMEPAD_SLOTS);
    let mut slots: [Option<GamepadId>; MAX_GAMEPAD_SLOTS as usize] = [None; MAX_GAMEPAD_SLOTS as usize];
    let mut last_states: [Option<GamepadState>; MAX_GAMEPAD_SLOTS as usize] =
        [None; MAX_GAMEPAD_SLOTS as usize];

    while running.load(Ordering::Acquire) {
        while let Some(ev) = gilrs.next_event() {
            if matches!(ev.event, EventType::Disconnected) {
                for slot in 0..max_slots {
                    if slots[slot] == Some(ev.id) {
                        slots[slot] = None;
                        last_states[slot] = None;
                        let _ = event_tx.try_send(InputEvent::GamepadDisconnect {
                            pad_index: slot as u8,
                        });
                    }
                }
            }
        }

        // Verify previously mapped controllers remain connected and sync all active slots.
        for slot in 0..max_slots {
            if let Some(id) = slots[slot] {
                if !gilrs.gamepad(id).is_connected() {
                    slots[slot] = None;
                    last_states[slot] = None;
                    let _ = event_tx.try_send(InputEvent::GamepadDisconnect {
                        pad_index: slot as u8,
                    });
                }
            }
        }

        for (id, gp) in gilrs.gamepads() {
            if !gp.is_connected() {
                continue;
            }
            let slot = match slots.iter().position(|&s| s == Some(id)) {
                Some(idx) => idx,
                None => match slots.iter().position(|s| s.is_none()) {
                    Some(empty) => {
                        slots[empty] = Some(id);
                        info!(slot = empty, name = %gp.name(), "Mapped client gamepad to virtual slot");
                        empty
                    }
                    None => continue,
                },
            };

            let state = snapshot_gamepad(slot as u8, &gp);
            if last_states[slot] != Some(state) {
                last_states[slot] = Some(state);
                let _ = event_tx.try_send(InputEvent::GamepadState(state));
            }
        }

        thread::sleep(POLL_INTERVAL);
    }

    // Release active virtual gamepads cleanly when client closes.
    for (slot, maybe_id) in slots.iter().enumerate() {
        if maybe_id.is_some() {
            let _ = event_tx.try_send(InputEvent::GamepadDisconnect {
                pad_index: slot as u8,
            });
        }
    }
}

fn snapshot_gamepad(pad_index: u8, gp: &Gamepad<'_>) -> GamepadState {
    let mut buttons = 0u16;

    let map = [
        (Button::South, gamepad_buttons::A),
        (Button::East, gamepad_buttons::B),
        (Button::West, gamepad_buttons::X),
        (Button::North, gamepad_buttons::Y),
        (Button::LeftTrigger, gamepad_buttons::LB),
        (Button::RightTrigger, gamepad_buttons::RB),
        (Button::Select, gamepad_buttons::BACK),
        (Button::Start, gamepad_buttons::START),
        (Button::Mode, gamepad_buttons::GUIDE),
        (Button::LeftThumb, gamepad_buttons::LTHUMB),
        (Button::RightThumb, gamepad_buttons::RTHUMB),
        (Button::DPadUp, gamepad_buttons::UP),
        (Button::DPadDown, gamepad_buttons::DOWN),
        (Button::DPadLeft, gamepad_buttons::LEFT),
        (Button::DPadRight, gamepad_buttons::RIGHT),
    ];
    for (btn, flag) in map {
        if gp.is_pressed(btn) {
            buttons |= flag;
        }
    }

    let dpad_x = gp.value(Axis::DPadX);
    let dpad_y = gp.value(Axis::DPadY);
    if dpad_x < -0.5 {
        buttons |= gamepad_buttons::LEFT;
    } else if dpad_x > 0.5 {
        buttons |= gamepad_buttons::RIGHT;
    }
    if dpad_y > 0.5 {
        buttons |= gamepad_buttons::UP;
    } else if dpad_y < -0.5 {
        buttons |= gamepad_buttons::DOWN;
    }

    let lt = gp
        .button_data(Button::LeftTrigger2)
        .map(|d| d.value())
        .unwrap_or_else(|| if gp.is_pressed(Button::LeftTrigger2) { 1.0 } else { 0.0 });
    let rt = gp
        .button_data(Button::RightTrigger2)
        .map(|d| d.value())
        .unwrap_or_else(|| if gp.is_pressed(Button::RightTrigger2) { 1.0 } else { 0.0 });

    let (thumb_lx, thumb_ly) = apply_stick_deadzone(
        gp.value(Axis::LeftStickX),
        gp.value(Axis::LeftStickY),
        DEFAULT_STICK_DEADZONE,
    );
    let (thumb_rx, thumb_ry) = apply_stick_deadzone(
        gp.value(Axis::RightStickX),
        gp.value(Axis::RightStickY),
        DEFAULT_STICK_DEADZONE,
    );

    GamepadState {
        pad_index,
        buttons,
        left_trigger: axis_to_trigger(lt),
        right_trigger: axis_to_trigger(rt),
        thumb_lx,
        thumb_ly,
        thumb_rx,
        thumb_ry,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadzone_zeros_drift_and_scales_full_deflection() {
        assert_eq!(apply_stick_deadzone(0.03, -0.04, 0.08), (0, 0));
        assert_eq!(apply_stick_deadzone(f32::NAN, 0.5, 0.08), (0, 0));

        let (x, y) = apply_stick_deadzone(1.0, 0.0, 0.08);
        assert_eq!(x, 32767);
        assert_eq!(y, 0);

        let (x2, y2) = apply_stick_deadzone(0.0, -1.0, 0.08);
        assert_eq!(x2, 0);
        assert_eq!(y2, -32767);

        // Midway deflection after deadzone stays proportional and < 32767.
        let (xm, ym) = apply_stick_deadzone(0.54, 0.0, 0.08);
        assert!(xm > 14_000 && xm < 19_000, "xm={xm}");
        assert_eq!(ym, 0);
    }

    #[test]
    fn trigger_quantizes_and_sanitizes() {
        assert_eq!(axis_to_trigger(-0.2), 0);
        assert_eq!(axis_to_trigger(f32::INFINITY), 0);
        assert_eq!(axis_to_trigger(0.5), 128);
        assert_eq!(axis_to_trigger(1.5), 255);
    }
}
