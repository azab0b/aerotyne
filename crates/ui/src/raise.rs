//! Raises an already mapped Wayland window. winit hands an activation token to the compositor only
//! when it creates a window, so for one that is already open we talk xdg-activation ourselves, on
//! winit's connection but with our own event queue.
use slint::winit_030::winit::{
    raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle},
    window::Window,
};
use wayland_backend::client::{Backend, ObjectId};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_registry::WlRegistry, wl_surface::WlSurface},
};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1;

struct Ignore;

impl Dispatch<WlRegistry, GlobalListContents> for Ignore {
    fn event(_: &mut Self, _: &WlRegistry, _: <WlRegistry as Proxy>::Event, _: &GlobalListContents,
        _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<XdgActivationV1, ()> for Ignore {
    fn event(_: &mut Self, _: &XdgActivationV1, _: <XdgActivationV1 as Proxy>::Event, _: &(),
        _: &Connection, _: &QueueHandle<Self>) {}
}

/// Returns false when this is not Wayland or the compositor has no xdg-activation.
pub fn activate(window: &Window, token: &str) -> bool {
    try_activate(window, token).unwrap_or_else(|e| {
        log::debug!("xdg-activation: {e}");
        false
    })
}

fn try_activate(window: &Window, token: &str) -> anyhow::Result<bool> {
    let (RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(surface)) =
        (window.display_handle()?.as_raw(), window.window_handle()?.as_raw())
    else {
        return Ok(false);
    };
    // SAFETY: both pointers come from the live winit window we borrow, and winit keeps its
    // connection open for longer than this function runs.
    let (conn, surface) = unsafe {
        let conn = Connection::from_backend(Backend::from_foreign_display(display.display.as_ptr().cast()));
        let id = ObjectId::from_ptr(WlSurface::interface(), surface.surface.as_ptr().cast())?;
        let surface = WlSurface::from_id(&conn, id)?;
        (conn, surface)
    };
    let (globals, queue) = registry_queue_init::<Ignore>(&conn)?;
    let activation: XdgActivationV1 = globals.bind(&queue.handle(), 1..=1, ())?;
    activation.activate(token.into(), &surface);
    activation.destroy();
    conn.flush()?;
    Ok(true)
}
