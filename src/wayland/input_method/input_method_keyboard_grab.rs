use std::{
    fmt,
    sync::{Arc, Mutex},
};

use tracing::warn;
use wayland_protocols_misc::zwp_input_method_v2::server::zwp_input_method_keyboard_grab_v2::{
    self, ZwpInputMethodKeyboardGrabV2,
};
use wayland_server::{Resource, backend::ClientId, protocol::wl_keyboard::KeymapFormat};

use super::{InputMethodHandler, input_method_handle::Children};
use crate::input::{
    SeatHandler,
    keyboard::{
        GrabStartData as KeyboardGrabStartData, KeyboardGrab, KeyboardHandle, KeyboardInnerHandle,
        KeymapFile, KeymapFileId, ModifiersState, SerializedMods,
    },
};
use crate::{
    backend::input::{InputTime, KeyState, Keycode},
    utils::{SERIAL_COUNTER, Serial},
    wayland::Dispatch2,
};

#[derive(Default, Debug)]
pub(crate) struct InputMethodKeyboard {
    pub grab: Option<ZwpInputMethodKeyboardGrabV2>,
    pub keymap_id: Option<KeymapFileId>,
    suspended: bool,
}

/// Handle to an input method instance
#[derive(Default, Debug, Clone)]
pub struct InputMethodKeyboardGrab {
    pub(crate) inner: Arc<Mutex<InputMethodKeyboard>>,
}

impl InputMethodKeyboard {
    fn send_keymap(&mut self, file: &KeymapFile) -> bool {
        let grab = self.grab.as_ref().unwrap();
        if let Err(err) = file.with_fd(false, |fd, size| {
            grab.keymap(KeymapFormat::XkbV1, fd, size as u32)
        }) {
            warn!(?err, "Failed to send keymap to input method");
            return false;
        }
        self.keymap_id = Some(file.id());
        true
    }

    fn modifiers(&self, serial: Serial, mods: SerializedMods) {
        self.grab.as_ref().unwrap().modifiers(
            serial.into(),
            mods.depressed,
            mods.latched,
            mods.locked,
            mods.layout_effective,
        );
    }
}

impl InputMethodKeyboardGrab {
    pub(super) fn install<D: SeatHandler + InputMethodHandler>(
        &self,
        state: &mut D,
        keyboard: &KeyboardHandle<D>,
        object: ZwpInputMethodKeyboardGrabV2,
        suspended: bool,
    ) {
        self.release::<D>(state, None);
        let guard = keyboard.arc.internal.lock().unwrap();
        object.repeat_info(guard.repeat_rate, guard.repeat_delay);
        let mods = if suspended {
            Default::default()
        } else {
            guard.mods_state.serialized
        };
        drop(guard);
        let mut inner = self.inner.lock().unwrap();
        inner.grab = Some(object);
        inner.suspended = suspended;
        if inner.send_keymap(&keyboard.arc.keymap.lock().unwrap()) {
            inner.modifiers(SERIAL_COUNTER.next_serial(), mods);
        }
        drop(inner);
        keyboard.set_grab(state, self.clone(), SERIAL_COUNTER.next_serial());
    }

    // The seat may have replaced its keyboard since this child was created.
    fn owner<D: SeatHandler>(
        &self,
        child: Option<&ZwpInputMethodKeyboardGrabV2>,
    ) -> Option<KeyboardHandle<D>> {
        let inner = self.inner.lock().unwrap();
        let grab = inner.grab.as_ref()?;
        if child.is_some_and(|child| child != grab) {
            return None;
        }
        grab.data::<InputMethodKeyboardUserData<D>>()?
            .keyboard_handle
            .clone()
    }

    pub(super) fn set_suspended<D: SeatHandler>(&self, suspended: bool) {
        let Some(keyboard) = self.owner::<D>(None) else {
            return;
        };
        let mut inner = self.inner.lock().unwrap();
        inner.suspended = suspended;
        if !suspended && inner.send_keymap(&keyboard.arc.keymap.lock().unwrap()) {
            inner.modifiers(SERIAL_COUNTER.next_serial(), keyboard.modifier_state().serialized);
        }
    }

    pub(super) fn release<D: SeatHandler + InputMethodHandler>(
        &self,
        state: &mut D,
        child: Option<&ZwpInputMethodKeyboardGrabV2>,
    ) {
        if let Some(keyboard) = self.owner::<D>(child) {
            // Every replacement runs unset, so a live child still owns this grab.
            keyboard.unset_grab(state);
        }
    }
}

impl<D: SeatHandler + InputMethodHandler> KeyboardGrab<D> for InputMethodKeyboardGrab {
    fn input(
        &mut self,
        data: &mut D,
        handle: &mut KeyboardInnerHandle<'_, D>,
        keycode: Keycode,
        key_state: KeyState,
        modifiers: Option<ModifiersState>,
        serial: Serial,
        time: InputTime,
    ) {
        let mut inner = self.inner.lock().unwrap();
        if inner.suspended {
            drop(inner);
            handle.input(data, keycode, key_state, modifiers, serial, time);
            return;
        }
        // A virtual keyboard can change the map. Compare content IDs to avoid looping
        // when an IME returns a key using the same map.
        let changed = handle.with_keymap_file(|file| {
            if inner.keymap_id == Some(file.id()) {
                Some(false)
            } else {
                inner.send_keymap(file).then_some(true)
            }
        });
        let Some(changed) = changed else { return };
        if changed {
            inner.modifiers(serial, handle.modifier_state().serialized);
        }
        inner
            .grab
            .as_ref()
            .unwrap()
            .key(serial.into(), time.millis(), keycode.raw() - 8, key_state.into());
        if !changed && let Some(mods) = modifiers {
            inner.modifiers(serial, mods.serialized);
        }
    }

    fn input_repeat(
        &mut self,
        data: &mut D,
        handle: &mut KeyboardInnerHandle<'_, D>,
        keycode: Keycode,
        serial: Serial,
        time: InputTime,
    ) {
        // Only wl_keyboard has compositor-side repeats, not input-method-v2.
        if self.inner.lock().unwrap().suspended {
            handle.input_repeat(data, keycode, serial, time);
        }
    }

    fn update_repeat_info(&mut self, rate: i32, delay: i32) {
        if let Some(grab) = &self.inner.lock().unwrap().grab {
            grab.repeat_info(rate, delay);
        }
    }

    fn sync(&mut self, _data: &mut D, handle: &mut KeyboardInnerHandle<'_, D>) {
        let mut inner = self.inner.lock().unwrap();
        if !inner.suspended
            && handle.with_keymap_file(|file| inner.keymap_id == Some(file.id()) || inner.send_keymap(file))
        {
            inner.modifiers(SERIAL_COUNTER.next_serial(), handle.modifier_state().serialized);
        }
    }

    fn set_focus(
        &mut self,
        data: &mut D,
        handle: &mut KeyboardInnerHandle<'_, D>,
        focus: Option<<D as SeatHandler>::KeyboardFocus>,
        serial: crate::utils::Serial,
    ) {
        handle.set_focus(data, focus, serial)
    }

    fn start_data(&self) -> &KeyboardGrabStartData<D> {
        &KeyboardGrabStartData { focus: None }
    }

    fn unset(&mut self, data: &mut D) {
        let mut inner = self.inner.lock().unwrap();
        if inner.grab.take().is_some() {
            inner.keymap_id = None;
            drop(inner);
            data.keyboard_grab_ended();
        }
    }
}

/// User data of ZwpInputKeyboardGrabV2 object
pub struct InputMethodKeyboardUserData<D: SeatHandler> {
    pub(super) handle: InputMethodKeyboardGrab,
    pub(super) children: Children,
    pub(crate) keyboard_handle: Option<KeyboardHandle<D>>,
}

impl<D: SeatHandler> fmt::Debug for InputMethodKeyboardUserData<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InputMethodKeyboardUserData")
            .field("handle", &self.handle)
            .field("keyboard_handle", &self.keyboard_handle)
            .finish()
    }
}

impl<D: SeatHandler + InputMethodHandler + 'static> Dispatch2<ZwpInputMethodKeyboardGrabV2, D>
    for InputMethodKeyboardUserData<D>
{
    fn destroyed(&self, state: &mut D, _client: ClientId, object: &ZwpInputMethodKeyboardGrabV2) {
        self.children.lock().unwrap().remove(&object.id());
        self.handle.release(state, Some(object));
    }

    fn request(
        &self,
        _state: &mut D,
        _client: &wayland_server::Client,
        _resource: &ZwpInputMethodKeyboardGrabV2,
        request: zwp_input_method_keyboard_grab_v2::Request,
        _dhandle: &wayland_server::DisplayHandle,
        _data_init: &mut wayland_server::DataInit<'_, D>,
    ) {
        match request {
            zwp_input_method_keyboard_grab_v2::Request::Release => {
                // Nothing to do
            }
            _ => unreachable!(),
        }
    }
}
