use std::sync::{Arc, Mutex, Weak};

use wayland_protocols_misc::zwp_input_method_v2::server::zwp_input_popup_surface_v2::{
    self, ZwpInputPopupSurfaceV2,
};
use wayland_server::{Resource, backend::ClientId, protocol::wl_surface::WlSurface};

use super::input_method_handle::{Children, InputMethod};
use crate::{
    utils::{
        Logical, Point, Rectangle,
        alive_tracker::{AliveTracker, IsAlive},
    },
    wayland::Dispatch2,
};

/// A handle to an input method popup surface
#[derive(Debug, Clone)]
pub struct PopupSurface {
    /// The surface role for the input method popup
    pub surface_role: ZwpInputPopupSurfaceV2,
    surface: WlSurface,
    /// Protected cursor area.
    pub(crate) rectangle: Arc<Mutex<Rectangle<i32, Logical>>>,
    /// Location of the popup surface.
    location: Arc<Mutex<Point<i32, Logical>>>,
    /// Current parent of the IME popup.
    parent: Option<PopupParent>,
}

impl PopupSurface {
    pub(crate) fn new(surface_role: ZwpInputPopupSurfaceV2, surface: WlSurface) -> Self {
        Self {
            surface_role,
            rectangle: Default::default(),
            location: Default::default(),
            surface,
            parent: None,
        }
    }

    /// Is the input method popup surface referred by this handle still alive?
    #[inline]
    pub fn alive(&self) -> bool {
        let role_data: &InputMethodPopupSurfaceUserData = self.surface_role.data().unwrap();
        role_data.alive_tracker.alive() && self.surface.alive()
    }

    /// Access to the underlying `wl_surface` of this popup
    #[inline]
    pub fn wl_surface(&self) -> &WlSurface {
        &self.surface
    }

    /// Access to the parent surface associated with this popup
    pub fn get_parent(&self) -> Option<&PopupParent> {
        self.parent.as_ref()
    }

    /// Set the IME popup surface parent.
    pub fn set_parent(&mut self, parent: Option<PopupParent>) {
        self.parent = parent;
    }

    /// Used to access the location of an input popup surface relative to the parent
    pub fn location(&self) -> Point<i32, Logical> {
        *self.location.lock().unwrap()
    }

    /// Set location of the popup surface relative to the parent. The primary use for this function
    /// is to adjust the popup during rendering.
    ///
    /// Setting this value **won't update** the [`text_input_rectangle`].
    ///
    /// [`text_input_rectangle`]: Self::text_input_rectangle
    pub fn set_location(&self, location: Point<i32, Logical>) {
        *self.location.lock().unwrap() = location;
    }

    /// The region compositor shouldn't obscure when placing the popup within the
    /// client.
    pub fn text_input_rectangle(&self) -> Rectangle<i32, Logical> {
        *self.rectangle.lock().unwrap()
    }

    pub(super) fn update_rectangle(&mut self, rect: Rectangle<i32, Logical>) {
        if rect != Rectangle::default() || self.text_input_rectangle() != rect {
            self.set_text_input_rectangle(rect.loc.x, rect.loc.y, rect.size.w, rect.size.h);
        } else {
            self.set_location(rect.loc);
        }
    }

    /// Set relative location of text cursor.
    ///
    /// Setting this value **will update** the [`location`] to the new `x` and `y`.
    ///
    /// [`location`]: Self::location
    pub fn set_text_input_rectangle(&mut self, x: i32, y: i32, width: i32, height: i32) {
        *self.rectangle.lock().unwrap() = Rectangle::new((x, y).into(), (width, height).into());
        *self.location.lock().unwrap() = (x, y).into();
        self.surface_role.text_input_rectangle(x, y, width, height);
    }
}

impl std::cmp::PartialEq for PopupSurface {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.surface_role == other.surface_role
    }
}

/// Parent surface and location for the IME popup.
#[derive(Debug, Clone)]
pub struct PopupParent {
    /// The surface IME popup is present over.
    pub surface: WlSurface,
    /// The location of the parent surface.
    pub location: Rectangle<i32, Logical>,
}

/// User data of ZwpInputPopupSurfaceV2 object
#[derive(Debug)]
pub struct InputMethodPopupSurfaceUserData {
    pub(super) alive_tracker: AliveTracker,
    pub(super) children: Children,
    pub(super) handle: Weak<Mutex<InputMethod>>,
}

impl<D: super::InputMethodHandler> Dispatch2<ZwpInputPopupSurfaceV2, D> for InputMethodPopupSurfaceUserData {
    fn request(
        &self,
        _state: &mut D,
        _client: &wayland_server::Client,
        _resource: &ZwpInputPopupSurfaceV2,
        request: zwp_input_popup_surface_v2::Request,
        _dhandle: &wayland_server::DisplayHandle,
        _data_init: &mut wayland_server::DataInit<'_, D>,
    ) {
        match request {
            zwp_input_popup_surface_v2::Request::Destroy => {
                // Nothing to do
            }
            _ => unreachable!(),
        }
    }

    fn destroyed(&self, state: &mut D, _client: ClientId, object: &ZwpInputPopupSurfaceV2) {
        self.alive_tracker.destroy_notify();
        self.children.lock().unwrap().remove(&object.id());
        let Some(handle) = self.handle.upgrade() else {
            return;
        };
        let popup = handle.lock().unwrap().remove_popup(object);
        if let Some(popup) = popup.filter(|p| p.get_parent().is_some()) {
            state.dismiss_popup(popup);
        }
    }
}
