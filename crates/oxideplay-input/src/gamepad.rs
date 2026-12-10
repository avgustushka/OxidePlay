//! Host-side virtual Xbox 360 controller emulation via ViGEmBus (`vigem-client`).

use crate::InputError;
use oxideplay_proto::{GamepadState, MAX_GAMEPAD_SLOTS};
use std::sync::Arc;
use tracing::{info, warn};
use vigem_client::{Client, TargetId, XButtons, XGamepad, Xbox360Wired};

/// Converts protocol [`GamepadState`] into a ViGEm [`XGamepad`] report.
pub fn to_vigem_xgamepad(state: GamepadState) -> XGamepad {
    XGamepad {
        buttons: XButtons::from(state.buttons),
        left_trigger: state.left_trigger,
        right_trigger: state.right_trigger,
        thumb_lx: state.thumb_lx,
        thumb_ly: state.thumb_ly,
        thumb_rx: state.thumb_rx,
        thumb_ry: state.thumb_ry,
    }
}

/// Manages up to 4 virtual wired Xbox 360 controllers backed by the ViGEmBus driver.
pub struct VigemGamepadManager {
    client: Option<Arc<Client>>,
    unavailable: bool,
    slots: [Option<Xbox360Wired<Arc<Client>>>; MAX_GAMEPAD_SLOTS as usize],
}

impl Default for VigemGamepadManager {
    fn default() -> Self {
        Self::new()
    }
}

impl VigemGamepadManager {
    /// Creates an uninitialized ViGEm manager (connects lazily on first gamepad event).
    pub fn new() -> Self {
        Self {
            client: None,
            unavailable: false,
            slots: Default::default(),
        }
    }

    fn ensure_client(&mut self) -> Option<Arc<Client>> {
        if self.unavailable {
            return None;
        }
        if let Some(ref client) = self.client {
            return Some(Arc::clone(client));
        }

        match Client::connect() {
            Ok(client) => {
                let arc = Arc::new(client);
                self.client = Some(Arc::clone(&arc));
                info!("Connected to ViGEmBus virtual gamepad driver");
                Some(arc)
            }
            Err(err) => {
                self.unavailable = true;
                warn!(
                    error = ?err,
                    "ViGEmBus driver unavailable on host; gamepad injection disabled (install Nefarius ViGEmBus to enable)"
                );
                None
            }
        }
    }

    /// Updates virtual controller slot `state.pad_index` (plugging it in lazily if needed).
    pub fn update(&mut self, state: GamepadState) -> Result<(), InputError> {
        if state.pad_index >= MAX_GAMEPAD_SLOTS {
            return Ok(());
        }
        let slot_idx = usize::from(state.pad_index);

        if self.slots[slot_idx].is_none() {
            let Some(client) = self.ensure_client() else {
                return Ok(());
            };
            let mut target = Xbox360Wired::new(client, TargetId::XBOX360_WIRED);
            target
                .plugin()
                .map_err(|e| InputError::Gamepad(format!("ViGEm plugin slot {slot_idx}: {e:?}")))?;
            target.wait_ready().map_err(|e| {
                InputError::Gamepad(format!("ViGEm wait_ready slot {slot_idx}: {e:?}"))
            })?;
            info!(slot = slot_idx, "Plugged in virtual Xbox 360 controller");
            self.slots[slot_idx] = Some(target);
        }

        if let Some(ref mut target) = self.slots[slot_idx] {
            let report = to_vigem_xgamepad(state);
            target.update(&report).map_err(|e| {
                InputError::Gamepad(format!("ViGEm update slot {slot_idx}: {e:?}"))
            })?;
        }
        Ok(())
    }

    /// Neutralizes and unplugs virtual controller slot `pad_index`.
    pub fn disconnect(&mut self, pad_index: u8) -> Result<(), InputError> {
        if pad_index >= MAX_GAMEPAD_SLOTS {
            return Ok(());
        }
        let slot_idx = usize::from(pad_index);
        if let Some(mut target) = self.slots[slot_idx].take() {
            let _ = target.update(&XGamepad::default());
            drop(target);
            info!(slot = slot_idx, "Unplugged virtual Xbox 360 controller");
        }
        Ok(())
    }

    /// Neutralizes and unplugs all active virtual controllers.
    pub fn disconnect_all(&mut self) {
        for idx in 0..MAX_GAMEPAD_SLOTS {
            let _ = self.disconnect(idx);
        }
    }
}

impl Drop for VigemGamepadManager {
    fn drop(&mut self) {
        self.disconnect_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxideplay_proto::gamepad_buttons;

    #[test]
    fn maps_gamepad_state_to_vigem_xgamepad() {
        let state = GamepadState {
            pad_index: 2,
            buttons: gamepad_buttons::A | gamepad_buttons::START | gamepad_buttons::RB,
            left_trigger: 64,
            right_trigger: 255,
            thumb_lx: -32768,
            thumb_ly: 16384,
            thumb_rx: 32767,
            thumb_ry: -1024,
        };
        let xpad = to_vigem_xgamepad(state);
        assert_eq!(
            xpad.buttons.raw,
            XButtons::A | XButtons::START | XButtons::RB
        );
        assert_eq!(xpad.left_trigger, 64);
        assert_eq!(xpad.right_trigger, 255);
        assert_eq!(xpad.thumb_lx, -32768);
        assert_eq!(xpad.thumb_ly, 16384);
        assert_eq!(xpad.thumb_rx, 32767);
        assert_eq!(xpad.thumb_ry, -1024);
    }
}
