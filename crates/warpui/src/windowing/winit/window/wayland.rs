use wayland_client::backend::{Backend, ObjectId};
use wayland_client::protocol::wl_registry;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1;
use winit::event_loop::OwnedDisplayHandle;
use winit::raw_window_handle::{
    HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
};

use super::Window;

/// Winit accepts activation tokens when creating a window, but not for existing surfaces.
pub(crate) struct WaylandActivation {
    connection: Connection,
    queue: EventQueue<Globals>,
    globals: Globals,
    _display: OwnedDisplayHandle,
}

impl WaylandActivation {
    pub(crate) fn new(display: OwnedDisplayHandle) -> Option<Self> {
        let RawDisplayHandle::Wayland(handle) = display.display_handle().ok()?.as_raw() else {
            return None;
        };
        // SAFETY: The owned winit display outlives the borrowed connection and its event queue.
        let backend = unsafe { Backend::from_foreign_display(handle.display.as_ptr().cast()) };
        let connection = Connection::from_backend(backend);
        let queue = connection.new_event_queue();
        // Request the registry once, before the first window is created. Winit reads the replies
        // from the shared socket, so activation never needs to block on a compositor round trip.
        connection.display().get_registry(&queue.handle(), ());
        Some(Self {
            connection,
            queue,
            globals: Globals::default(),
            _display: display,
        })
    }

    pub(crate) fn activate(&mut self, window: &Window, token: String) {
        let inner = window.inner.borrow();
        let Some(inner) = inner.as_ref() else { return };
        if self.queue.dispatch_pending(&mut self.globals).is_err() {
            return;
        }
        let Some(activation) = &self.globals.activation else {
            return;
        };
        let Ok(handle) = inner.window.window_handle() else {
            return;
        };
        let RawWindowHandle::Wayland(handle) = handle.as_raw() else {
            return;
        };
        // SAFETY: Winit owns this wl_surface on the same display. Neither the ID nor the proxy
        // escapes the window borrow.
        let Ok(id) =
            (unsafe { ObjectId::from_ptr(WlSurface::interface(), handle.surface.as_ptr().cast()) })
        else {
            return;
        };
        if let Ok(surface) = WlSurface::from_id(&self.connection, id) {
            activation.activate(token, &surface);
            let _ = self.connection.flush();
        }
    }
}

#[derive(Default)]
struct Globals {
    activation: Option<XdgActivationV1>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Globals {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name, interface, ..
        } = event
            && interface == XdgActivationV1::interface().name
        {
            state.activation = Some(registry.bind(name, 1, queue, ()));
        }
    }
}

delegate_noop!(Globals: XdgActivationV1);
