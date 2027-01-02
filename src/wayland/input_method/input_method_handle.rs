use std::{
    collections::HashSet,
    fmt,
    sync::{Arc, Mutex},
};

use smallvec::SmallVec;
use wayland_protocols_misc::zwp_input_method_v2::server::{
    zwp_input_method_keyboard_grab_v2::ZwpInputMethodKeyboardGrabV2,
    zwp_input_method_v2::{self, ZwpInputMethodV2},
    zwp_input_popup_surface_v2::ZwpInputPopupSurfaceV2,
};
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, Resource};
use wayland_server::{
    backend::{ClientId, ObjectId},
    protocol::wl_surface::WlSurface,
};

use crate::{
    input::{SeatHandler, WeakSeat},
    utils::{Logical, Rectangle, alive_tracker::AliveTracker},
    wayland::{
        Dispatch2, compositor,
        seat::WaylandFocus,
        text_input::{TextInputHandle, TextInputState},
    },
};

use super::{
    INPUT_POPUP_SURFACE_ROLE, InputMethodHandler, InputMethodKeyboardUserData,
    InputMethodPopupSurfaceUserData,
    input_method_keyboard_grab::InputMethodKeyboardGrab,
    input_method_popup_surface::{PopupParent, PopupSurface},
};

#[derive(Default, Debug)]
pub(crate) struct InputMethod {
    pub instance: Option<Instance>,
}

#[derive(Default, Debug)]
struct PendingEdit {
    commit_string: Option<String>,
    preedit: Option<(String, i32, i32)>,
    delete_surrounding: Option<(u32, u32)>,
}

#[derive(Debug)]
struct Activation {
    first_serial: u32,
    pending: PendingEdit,
    rectangle: Rectangle<i32, Logical>,
}

impl Activation {
    fn request(&mut self, request: zwp_input_method_v2::Request, current: u32) -> Option<PendingEdit> {
        use zwp_input_method_v2::Request;
        match request {
            Request::CommitString { text } => self.pending.commit_string = Some(text),
            Request::SetPreeditString {
                text,
                cursor_begin,
                cursor_end,
            } => {
                self.pending.preedit = Some((text, cursor_begin, cursor_end));
            }
            Request::DeleteSurroundingText {
                before_length,
                after_length,
            } => {
                self.pending.delete_surrounding = Some((before_length, after_length));
            }
            Request::Commit { serial } => {
                // Consume even a rejected transaction. A late reply is valid within
                // this activation, but a foreign done would clear the new preedit.
                let edit = std::mem::take(&mut self.pending);
                return (serial.wrapping_sub(self.first_serial) <= current.wrapping_sub(self.first_serial))
                    .then_some(edit);
            }
            _ => unreachable!(),
        }
        None
    }
}

#[derive(Debug)]
pub(crate) struct Instance {
    pub object: ZwpInputMethodV2,
    serial: u32,
    activation: Option<Activation>,
    popups: Vec<PopupSurface>,
}

impl Instance {
    /// Send the done incrementing the serial.
    pub(crate) fn done(&mut self) {
        self.object.done();
        self.serial = self.serial.wrapping_add(1);
    }
}

/// Handle to an input method instance
#[derive(Default, Debug, Clone)]
pub struct InputMethodHandle {
    pub(crate) inner: Arc<Mutex<InputMethod>>,
    keyboard_grab: InputMethodKeyboardGrab,
}

impl InputMethodHandle {
    pub(super) fn add_instance(&self, instance: &ZwpInputMethodV2) -> bool {
        let mut inner = self.inner.lock().unwrap();
        if inner.instance.is_some() {
            // Only one input method per seat: a newcomer is made unavailable and inert.
            instance.unavailable();
            return false;
        }
        inner.instance = Some(Instance {
            object: instance.clone(),
            serial: 0,
            activation: None,
            popups: Vec::new(),
        });
        true
    }

    /// Whether there's an active instance of input-method.
    pub fn has_instance(&self) -> bool {
        self.inner.lock().unwrap().instance.is_some()
    }

    /// The client of the active input method instance
    pub fn client(&self) -> Option<Client> {
        let inner = self.inner.lock().unwrap();
        inner.instance.as_ref()?.object.client()
    }

    /// Whether `object` is the seat's active input method instance.
    pub(super) fn is_active_instance(&self, object: &ZwpInputMethodV2) -> bool {
        self.inner
            .lock()
            .unwrap()
            .instance
            .as_ref()
            .is_some_and(|i| i.object.id() == object.id())
    }

    /// Indicates that an input method has grabbed a keyboard
    pub fn keyboard_grabbed(&self) -> bool {
        self.keyboard_grab.inner.lock().unwrap().grab.is_some()
    }

    /// The client of the input method that has grabbed the keyboard, if any.
    ///
    /// This is necessary since input methods like fcitx typically grab the
    /// keyboard, and forward unhandled keys through its own virtual keyboard.
    /// These may result in an infinite loop if forwarded back through the grab.
    /// The compositor should compare the client of virtual keyboards with this,
    /// and forward keys from them with
    /// [`KeyboardHandle::input_forward_bypassing_grab`](crate::input::keyboard::KeyboardHandle::input_forward_bypassing_grab).
    pub fn keyboard_grab_client(&self) -> Option<Client> {
        self.keyboard_grab.inner.lock().unwrap().grab.as_ref()?.client()
    }

    pub(crate) fn set_suspended<D: SeatHandler>(&self, suspended: bool) {
        self.keyboard_grab.set_suspended::<D>(suspended);
    }

    /// Publish an editor commit. Only an enable (or a newly bound method) starts a new serial range.
    pub(crate) fn update_editor<D: SeatHandler>(
        &self,
        state: &mut D,
        activate: Option<&WlSurface>,
        update: TextInputState,
    ) {
        let mut inner = self.inner.lock().unwrap();
        let Some(instance) = &mut inner.instance else {
            return;
        };
        let show = activate.is_some() && instance.activation.is_none();
        let rect = if activate.is_some() {
            let rect = update.cursor_rectangle.unwrap_or_default();
            instance.activation = Some(Activation {
                first_serial: instance.serial.wrapping_add(1),
                pending: PendingEdit::default(),
                rectangle: rect,
            });
            instance.object.activate();
            Some(rect)
        } else {
            let Some(active) = &mut instance.activation else {
                return;
            };
            update
                .cursor_rectangle
                .filter(|rect| *rect != active.rectangle)
                .inspect(|rect| active.rectangle = *rect)
        };
        if let Some((text, cursor, anchor)) = update.surrounding_text {
            instance.object.surrounding_text(text, cursor, anchor);
        }
        if let Some(cause) = update.text_change_cause {
            instance.object.text_change_cause(cause);
        }
        if let Some((hint, purpose)) = update.content_type {
            instance.object.content_type(hint, purpose);
        }
        let Some(rect) = rect.filter(|_| !instance.popups.is_empty()) else {
            instance.done();
            return;
        };
        let object = instance.object.clone();
        let data = object.data::<InputMethodUserData<D>>().unwrap();
        // A compositor can inspect seat state from any popup callback.
        let parent = if let Some(surface) = activate.filter(|_| show) {
            drop(inner);
            let parent = PopupParent {
                surface: surface.clone(),
                location: (data.popup_geometry_callback)(state, surface),
            };
            inner = self.inner.lock().unwrap();
            Some(parent)
        } else {
            None
        };
        let instance = inner.instance.as_mut().unwrap();
        let mut notifications = SmallVec::<[_; 1]>::new();
        for popup in &mut instance.popups {
            if let Some(parent) = &parent {
                popup.set_parent(Some(parent.clone()));
            }
            popup.update_rectangle(rect);
            notifications.push(popup.clone());
        }
        instance.done();
        drop(inner);
        let notify = if show {
            data.new_popup
        } else {
            data.popup_repositioned
        };
        for popup in notifications {
            notify(state, popup);
        }
    }

    pub(crate) fn deactivate_input_method<D: SeatHandler>(&self, state: &mut D) {
        let mut inner = self.inner.lock().unwrap();
        let Some(instance) = &mut inner.instance else {
            return;
        };
        if instance.activation.take().is_none() {
            return;
        }
        instance.object.deactivate();
        instance.done();
        let dismiss = instance
            .object
            .data::<InputMethodUserData<D>>()
            .unwrap()
            .dismiss_popup;
        let mut visible = SmallVec::<[_; 1]>::new();
        for popup in &mut instance.popups {
            visible.push(popup.clone());
            popup.set_parent(None);
        }
        drop(inner);
        for popup in visible {
            dismiss(state, popup);
        }
    }
}

impl InputMethod {
    pub(super) fn remove_popup(&mut self, object: &ZwpInputPopupSurfaceV2) -> Option<PopupSurface> {
        let popups = &mut self.instance.as_mut()?.popups;
        let index = popups.iter().position(|popup| popup.surface_role == *object)?;
        Some(popups.remove(index))
    }
}

// The protocol destroys all children with their parent, including superseded grabs.
pub(super) type Children = Arc<Mutex<HashSet<ObjectId>>>;

/// User data of ZwpInputMethodV2 object
pub struct InputMethodUserData<D: SeatHandler> {
    pub(super) handle: InputMethodHandle,
    pub(super) children: Children,
    pub(crate) text_input_handle: TextInputHandle<D>,
    pub(crate) seat: WeakSeat<D>,
    pub(crate) popup_geometry_callback: fn(&D, &WlSurface) -> Rectangle<i32, Logical>,
    pub(crate) new_popup: fn(&mut D, PopupSurface),
    pub(crate) popup_repositioned: fn(&mut D, PopupSurface),
    pub(crate) dismiss_popup: fn(&mut D, PopupSurface),
}

impl<D: SeatHandler + InputMethodHandler> InputMethodUserData<D> {
    fn add_popup(&self, state: &mut D, mut popup: PopupSurface) {
        let parent = self
            .text_input_handle
            .active_surface()
            .map(|surface| PopupParent {
                location: state.parent_geometry(&surface),
                surface,
            });
        let mut inner = self.handle.inner.lock().unwrap();
        let instance = inner.instance.as_mut().unwrap();
        if let (Some(active), Some(parent)) = (&instance.activation, parent) {
            popup.set_parent(Some(parent));
            popup.update_rectangle(active.rectangle);
            instance.popups.push(popup.clone());
            drop(inner);
            state.new_popup(popup);
        } else {
            instance.popups.push(popup);
        }
    }
}

impl<D: SeatHandler> fmt::Debug for InputMethodUserData<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InputMethodUserData")
            .field("handle", &self.handle)
            .field("text_input_handle", &self.text_input_handle)
            .finish()
    }
}

impl<D> Dispatch2<ZwpInputMethodV2, D> for InputMethodUserData<D>
where
    D: Dispatch<ZwpInputPopupSurfaceV2, InputMethodPopupSurfaceUserData>,
    D: Dispatch<ZwpInputMethodKeyboardGrabV2, InputMethodKeyboardUserData<D>>,
    D: SeatHandler,
    D: InputMethodHandler,
    <D as SeatHandler>::KeyboardFocus: WaylandFocus,
    D: 'static,
{
    fn request(
        &self,
        state: &mut D,
        _client: &Client,
        seat: &ZwpInputMethodV2,
        request: zwp_input_method_v2::Request,
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        // An inert newcomer drives nothing, but new-id requests must still init a child.
        match request {
            zwp_input_method_v2::Request::Destroy => {
                // Destroy callbacks may remove their own IDs. Release the lock first.
                let children = std::mem::take(&mut *self.children.lock().unwrap()).into_iter();
                let handle = dh.backend_handle();
                for child in children {
                    let _ = handle.destroy_object::<D>(&child);
                }
            }
            zwp_input_method_v2::Request::GetInputPopupSurface { id, surface } => {
                let role = data_init.init(
                    id,
                    InputMethodPopupSurfaceUserData {
                        alive_tracker: AliveTracker::default(),
                        children: self.children.clone(),
                        handle: Arc::downgrade(&self.handle.inner),
                    },
                );
                self.children.lock().unwrap().insert(role.id());
                if !self.handle.is_active_instance(seat) {
                    return;
                }
                // give_role alone permits reassignment of an identical role.
                if compositor::get_role(&surface).is_some()
                    || compositor::give_role(&surface, INPUT_POPUP_SURFACE_ROLE).is_err()
                {
                    // Protocol requires this raise an error, but doesn't define an error enum
                    seat.post_error(0u32, "Surface already has a role.");
                    return;
                }

                self.add_popup(state, PopupSurface::new(role, surface));
            }
            zwp_input_method_v2::Request::GrabKeyboard { keyboard } => {
                let keyboard_handle = self.seat.upgrade().and_then(|seat| seat.get_keyboard());
                let grab = &self.handle.keyboard_grab;
                let instance = data_init.init(
                    keyboard,
                    InputMethodKeyboardUserData {
                        handle: grab.clone(),
                        keyboard_handle: keyboard_handle.clone(),
                        children: self.children.clone(),
                    },
                );
                self.children.lock().unwrap().insert(instance.id());
                if !self.handle.is_active_instance(seat) {
                    return;
                }
                let Some(keyboard_handle) = keyboard_handle else {
                    instance.repeat_info(0, 0);
                    return;
                };
                grab.install(
                    state,
                    &keyboard_handle,
                    instance,
                    self.text_input_handle.is_suspended(),
                );
            }
            request => {
                let mut inner = self.handle.inner.lock().unwrap();
                let Some(instance) = inner.instance.as_mut().filter(|i| i.object == *seat) else {
                    return;
                };
                let Some(activation) = &mut instance.activation else {
                    return;
                };
                let Some(edit) = activation.request(request, instance.serial) else {
                    return;
                };
                drop(inner);
                self.text_input_handle.commit(|ti| {
                    if let Some((before, after)) = edit.delete_surrounding {
                        ti.delete_surrounding_text(before, after);
                    }
                    if let Some(text) = edit.commit_string {
                        ti.commit_string(Some(text));
                    }
                    if let Some((text, begin, end)) = edit.preedit {
                        ti.preedit_string(Some(text), begin, end);
                    }
                });
            }
        }
    }

    fn destroyed(&self, state: &mut D, _client: ClientId, input_method: &ZwpInputMethodV2) {
        let mut inner = self.handle.inner.lock().unwrap();
        let Some(instance) = inner.instance.take_if(|i| &i.object == input_method) else {
            return;
        };
        drop(inner);

        self.handle.keyboard_grab.release(state, None);
        self.text_input_handle.method_changed(state);
        for popup in instance.popups {
            let data = popup
                .surface_role
                .data::<InputMethodPopupSurfaceUserData>()
                .unwrap();
            data.alive_tracker.destroy_notify();
            if popup.get_parent().is_some() {
                state.dismiss_popup(popup);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Activation, PendingEdit, zwp_input_method_v2::Request};

    #[test]
    fn activation_accepts_only_its_own_edits_across_serial_wrap() {
        let mut active = Activation {
            first_serial: u32::MAX,
            pending: PendingEdit::default(),
            rectangle: Default::default(),
        };
        for serial in [u32::MAX - 1, 2] {
            active.request(Request::CommitString { text: "stale".into() }, 1);
            assert!(active.request(Request::Commit { serial }, 1).is_none());
            assert!(
                active
                    .request(Request::Commit { serial: 1 }, 1)
                    .unwrap()
                    .commit_string
                    .is_none()
            );
        }
        for serial in [u32::MAX, 0, 1] {
            active.request(Request::CommitString { text: "ok".into() }, 1);
            assert_eq!(
                active
                    .request(Request::Commit { serial }, 1)
                    .unwrap()
                    .commit_string
                    .as_deref(),
                Some("ok")
            );
        }
    }
}
