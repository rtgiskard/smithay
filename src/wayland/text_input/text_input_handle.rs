use std::{
    fmt, mem,
    sync::{Arc, Mutex},
};

use smallvec::SmallVec;
use wayland_protocols::wp::text_input::zv3::server::zwp_text_input_v3::{
    self, ChangeCause, ContentHint, ContentPurpose, ZwpTextInputV3,
};
use wayland_server::backend::ClientId;
use wayland_server::{Resource, protocol::wl_surface::WlSurface};

use crate::input::SeatHandler;
use crate::utils::{Logical, Rectangle};
use crate::wayland::{Dispatch2, input_method::InputMethodHandle, text_input::TextInputActivation};

#[derive(Default, Debug)]
struct Instance {
    serial: u32,
    pending: TextInputState,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct TextInputState {
    enable: Option<bool>,
    pub surrounding_text: Option<(String, u32, u32)>,
    pub content_type: Option<(ContentHint, ContentPurpose)>,
    pub cursor_rectangle: Option<Rectangle<i32, Logical>>,
    pub text_change_cause: Option<ChangeCause>,
}

struct Editor<D> {
    resource: ZwpTextInputV3,
    // A method may bind after the compositor has already enabled the editor.
    committed: TextInputState,
    // Keyboard focus changes don't require every SeatHandler to implement TextInputActivation.
    deactivated: fn(&mut D),
}

struct TextInput<D> {
    instances: Vec<(ZwpTextInputV3, Instance)>,
    focus: Option<WlSurface>,
    entered: Option<WlSurface>,
    editor: Option<Editor<D>>,
    compositor_input_method: bool,
    suspended: bool,
}

impl<D> TextInput<D> {
    fn focused(&self) -> impl Iterator<Item = (&ZwpTextInputV3, &WlSurface)> {
        let focus = self.entered.as_ref().filter(|s| s.is_alive());
        self.instances.iter().filter_map(move |(ti, _)| {
            let surface = focus?;
            ti.id().same_client_as(&surface.id()).then_some((ti, surface))
        })
    }

    fn active(&self) -> Option<(&ZwpTextInputV3, &WlSurface, u32)> {
        let editor = self.editor.as_ref()?;
        let surface = self.entered.as_ref().filter(|s| s.is_alive())?;
        let (ti, instance) = self.instances.iter().find(|(ti, _)| ti == &editor.resource)?;
        Some((ti, surface, instance.serial))
    }
}

/// Text input and editor state for one seat.
pub struct TextInputHandle<D: SeatHandler> {
    inner: Arc<Mutex<TextInput<D>>>,
    method: InputMethodHandle,
}

impl<D: SeatHandler> fmt::Debug for TextInputHandle<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TextInputHandle").finish_non_exhaustive()
    }
}

impl<D: SeatHandler> Clone for TextInputHandle<D> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            method: self.method.clone(),
        }
    }
}

impl<D: SeatHandler> TextInputHandle<D> {
    pub(super) fn new(method: InputMethodHandle) -> Self {
        Self {
            inner: Arc::new(Mutex::new(TextInput {
                instances: Vec::new(),
                focus: None,
                entered: None,
                editor: None,
                compositor_input_method: false,
                suspended: false,
            })),
            method,
        }
    }

    pub(super) fn add_instance(&self, instance: ZwpTextInputV3) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(focus) = inner.entered.as_ref().filter(|s| s.is_alive())
            && focus.id().same_client_as(&instance.id())
        {
            instance.enter(focus);
        }
        inner.instances.push((instance, Instance::default()));
    }

    /// Return the keyboard focus, even while text input is suspended.
    pub fn focus(&self) -> Option<WlSurface> {
        self.inner.lock().unwrap().focus.clone()
    }

    /// Move text-input focus, leaving the old editor before entering the new surface.
    /// Normally called by the Wayland keyboard target.
    pub fn set_focus(&self, state: &mut D, surface: Option<WlSurface>) {
        self.inner.lock().unwrap().focus = surface;
        self.update_focus(state);
    }

    /// Offer text input without a bound input method, for instance for remote text injection.
    /// A real method joining or leaving while this is enabled does not change focus.
    pub fn set_compositor_input_method(&self, state: &mut D, active: bool) {
        self.inner.lock().unwrap().compositor_input_method = active;
        self.update_focus(state);
    }

    /// Whether the compositor is acting as an input method for this seat.
    pub fn compositor_input_method(&self) -> bool {
        self.inner.lock().unwrap().compositor_input_method
    }

    /// Suspend text input and bypass the input method's keyboard grab on this seat.
    /// Suspend before focusing a protected surface. Resume only after restoring a safe
    /// focus: the grab receives fresh keyboard state and the client must enable again.
    pub fn set_suspended(&self, state: &mut D, suspended: bool) {
        let mut inner = self.inner.lock().unwrap();
        if inner.suspended == suspended {
            return;
        }
        inner.suspended = suspended;
        drop(inner);
        self.method.set_suspended::<D>(suspended);
        self.update_focus(state);
    }

    /// Whether text input is currently suspended for this seat.
    pub fn is_suspended(&self) -> bool {
        self.inner.lock().unwrap().suspended
    }

    pub(crate) fn method_changed(&self, state: &mut D) {
        self.update_focus(state);
        // The compositor may have provided uninterrupted service while the IME was absent.
        let inner = self.inner.lock().unwrap();
        if let Some(editor) = &inner.editor
            && let Some(surface) = inner.entered.as_ref().filter(|s| s.is_alive())
            && self.method.has_instance()
        {
            let surface = surface.clone();
            let snapshot = editor.committed.clone();
            drop(inner);
            self.method.update_editor(state, Some(&surface), snapshot);
        }
    }

    fn update_focus(&self, state: &mut D) {
        let has_method = self.method.has_instance();
        let mut inner = self.inner.lock().unwrap();
        let next = inner
            .focus
            .as_ref()
            .filter(|s| !inner.suspended && (has_method || inner.compositor_input_method) && s.is_alive())
            .cloned();
        if inner.entered == next {
            return;
        }
        let old = inner.editor.take();
        for (ti, surface) in inner.focused() {
            ti.leave(surface);
        }
        for (_, instance) in &mut inner.instances {
            instance.pending = Default::default();
        }
        inner.entered = next;
        for (ti, surface) in inner.focused() {
            ti.enter(surface);
        }
        drop(inner);
        self.finish_editor(state, old);
    }

    fn finish_editor(&self, state: &mut D, editor: Option<Editor<D>>) {
        if let Some(editor) = editor {
            self.method.deactivate_input_method(state);
            (editor.deactivated)(state);
        }
    }

    /// Insert text and send `done` with the editor's current commit count. Returns
    /// false if compositor input is disabled or no focused editor is enabled.
    pub fn commit_string(&self, text: String) -> bool {
        let inner = self.inner.lock().unwrap();
        if !inner.compositor_input_method {
            return false;
        }
        let Some((ti, _, serial)) = inner.active() else {
            return false;
        };
        ti.commit_string(Some(text));
        ti.done(serial);
        true
    }

    pub(in crate::wayland) fn commit(&self, edit: impl FnOnce(&ZwpTextInputV3)) {
        let inner = self.inner.lock().unwrap();
        if let Some((ti, _, serial)) = inner.active() {
            edit(ti);
            ti.done(serial);
        }
    }

    /// Access text inputs which have entered the focused surface.
    pub fn with_focused_text_input(&self, mut f: impl FnMut(&ZwpTextInputV3, &WlSurface)) {
        let inner = self.inner.lock().unwrap();
        let Some(surface) = inner.entered.clone() else {
            return;
        };
        let focused: SmallVec<[_; 1]> = inner.focused().map(|(ti, _)| ti.clone()).collect();
        drop(inner);
        for ti in focused {
            f(&ti, &surface);
        }
    }

    pub(in crate::wayland) fn active_surface(&self) -> Option<WlSurface> {
        let inner = self.inner.lock().unwrap();
        inner.editor.as_ref()?;
        inner
            .entered
            .as_ref()
            .filter(|surface| surface.is_alive())
            .cloned()
    }

    /// Access the enabled text input for the focused surface.
    pub fn with_active_text_input(&self, f: impl FnOnce(&ZwpTextInputV3, &WlSurface)) {
        let inner = self.inner.lock().unwrap();
        if let Some((ti, surface, _)) = inner.active() {
            let (ti, surface) = (ti.clone(), surface.clone());
            drop(inner);
            f(&ti, &surface);
        }
    }

    fn remove_instance(&self, state: &mut D, resource: &ZwpTextInputV3) {
        let mut inner = self.inner.lock().unwrap();
        inner.instances.retain(|(ti, _)| ti != resource);
        let old = inner.editor.take_if(|editor| &editor.resource == resource);
        drop(inner);
        self.finish_editor(state, old);
    }
}

impl TextInputState {
    // Only persistent fields are replayed when a new input method binds.
    fn merge(&mut self, update: &mut Self, publish: bool) {
        if update.surrounding_text.is_some() {
            self.surrounding_text = if publish {
                update.surrounding_text.clone()
            } else {
                update.surrounding_text.take()
            };
        }
        if update.content_type.is_some() {
            self.content_type = update.content_type;
        }
        if update.cursor_rectangle.is_some() {
            self.cursor_rectangle = update.cursor_rectangle;
        }
    }
}

impl<D: SeatHandler + TextInputActivation> TextInputHandle<D> {
    fn request(&self, state: &mut D, resource: &ZwpTextInputV3, request: zwp_text_input_v3::Request) {
        use zwp_text_input_v3::Request;
        let mut guard = self.inner.lock().unwrap();
        let TextInput {
            instances,
            entered,
            editor,
            ..
        } = &mut *guard;
        let Some((_, instance)) = instances.iter_mut().find(|(ti, _)| ti == resource) else {
            return;
        };
        if matches!(request, Request::Commit) {
            // The protocol counts even ignored commits, independently for each object.
            instance.serial = instance.serial.wrapping_add(1);
        }
        let Some(surface) = entered
            .as_ref()
            .filter(|s| s.is_alive() && s.id().same_client_as(&resource.id()))
        else {
            return;
        };
        let pending = &mut instance.pending;
        match request {
            Request::Enable | Request::Disable => {
                *pending = TextInputState {
                    enable: Some(matches!(request, Request::Enable)),
                    ..Default::default()
                };
            }
            Request::SetSurroundingText { text, cursor, anchor } => {
                pending.surrounding_text = Some((text, cursor as u32, anchor as u32));
            }
            Request::SetTextChangeCause { cause } => {
                pending.text_change_cause = Some(cause.into_result().unwrap_or(ChangeCause::Other));
            }
            Request::SetContentType { hint, purpose } => {
                pending.content_type = Some((
                    ContentHint::from_bits_truncate(u32::from(hint)),
                    purpose.into_result().unwrap_or(ContentPurpose::Normal),
                ));
            }
            Request::SetCursorRectangle { x, y, width, height } => {
                pending.cursor_rectangle = (width >= 0 && height >= 0 && (width > 0 || height > 0))
                    .then(|| Rectangle::new((x, y).into(), (width, height).into()));
            }
            Request::Commit => {
                let mut update = mem::take(pending);
                if editor.as_ref().is_some_and(|e| &e.resource != resource) {
                    return;
                }
                let activate = match update.enable {
                    Some(false) => {
                        let old = editor.take();
                        drop(guard);
                        self.finish_editor(state, old);
                        return;
                    }
                    Some(true) => {
                        *editor = Some(Editor {
                            resource: resource.clone(),
                            committed: Default::default(),
                            deactivated: D::deactivated,
                        });
                        Some(surface.clone())
                    }
                    None if editor.is_none() => return,
                    None => None,
                };
                let publish = self.method.has_instance();
                editor.as_mut().unwrap().committed.merge(&mut update, publish);
                drop(guard);
                let content_type = update.content_type;
                if publish {
                    self.method.update_editor(state, activate.as_ref(), update);
                }
                if activate.is_some() {
                    state.activated(content_type);
                }
            }
            Request::Destroy => {}
            _ => unreachable!(),
        }
    }
}

/// User data of a zwp_text_input_v3 object.
#[derive(Debug)]
pub struct TextInputUserData<D: SeatHandler> {
    pub(super) handle: TextInputHandle<D>,
}

impl<D: SeatHandler + TextInputActivation> Dispatch2<ZwpTextInputV3, D> for TextInputUserData<D> {
    fn request(
        &self,
        state: &mut D,
        _: &wayland_server::Client,
        resource: &ZwpTextInputV3,
        request: zwp_text_input_v3::Request,
        _: &wayland_server::DisplayHandle,
        _: &mut wayland_server::DataInit<'_, D>,
    ) {
        self.handle.request(state, resource, request);
    }

    fn destroyed(&self, state: &mut D, _: ClientId, resource: &ZwpTextInputV3) {
        self.handle.remove_instance(state, resource);
    }
}
