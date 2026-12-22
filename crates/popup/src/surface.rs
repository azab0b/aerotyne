//! The Wayland side: a layer surface in the bottom right corner.
use crate::card::{Card, MARGIN, Press};
use crate::life::Life;
use crate::view::View;
use crate::{Unsupported, fonts, spawn_reader};
use anyhow::Context as _;
use model::{DeviceState, Notice};
use slint::platform::software_renderer::PremultipliedRgbaColor;
use smithay_client_toolkit::compositor::{
    CompositorHandler, CompositorState, FrameCallbackData, Region,
};
use smithay_client_toolkit::dispatch2::Dispatch2;
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::reexports::calloop::{EventLoop, channel};
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::reexports::client::globals::{GlobalList, registry_queue_init};
use smithay_client_toolkit::reexports::client::protocol::{
    wl_output, wl_pointer, wl_seat, wl_shm, wl_surface, wl_touch,
};
use smithay_client_toolkit::reexports::client::{Connection, Proxy, QueueHandle};
use smithay_client_toolkit::reexports::protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::{self, WpFractionalScaleManagerV1},
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use smithay_client_toolkit::reexports::protocols::wp::viewporter::client::{
    wp_viewport::{self, WpViewport},
    wp_viewporter::{self, WpViewporter},
};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::pointer::{
    BTN_LEFT, CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec, ThemedPointer,
};
use smithay_client_toolkit::seat::touch::TouchHandler;
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
    LayerSurfaceConfigure,
};
use smithay_client_toolkit::shm::{Shm, ShmHandler, slot::SlotPool};
use smithay_client_toolkit::{delegate_dispatch2, delegate_registry, registry_handlers};
use std::time::Instant;

/// How far the card travels while fading, in logical pixels.
const SLIDE: f32 = MARGIN as f32;

struct App {
    registry: RegistryState,
    seats: SeatState,
    outputs: OutputState,
    compositor: CompositorState,
    shm: Shm,
    pool: Option<SlotPool>,
    layer: LayerSurface,
    /// Present when the compositor can do fractional scales.
    viewport: Option<(WpViewport, WpFractionalScaleV1)>,
    pointer: Option<ThemedPointer>,
    touch: Option<wl_touch::WlTouch>,
    finger: Option<(i32, (f64, f64))>,
    cursor: Option<CursorIcon>,

    card: Card,
    notice: Notice,
    view: View,
    /// Logical size last asked of the compositor.
    requested: (u32, u32),
    /// Starts with the first frame, not with the process.
    life: Option<Life>,
    configured: bool,
    frame_pending: bool,
    dirty: bool,
    exit: bool,
}

pub fn run() -> anyhow::Result<()> {
    let started = Instant::now();
    let conn = Connection::connect_to_env().map_err(|_| Unsupported::NoWayland)?;
    let (globals, mut queue) = registry_queue_init::<App>(&conn)?;
    let qh = queue.handle();
    let shell = LayerShell::bind(&globals, &qh).map_err(|_| Unsupported::NoLayerShell)?;
    let compositor = CompositorState::bind(&globals, &qh)?;
    let shm = Shm::bind(&globals, &qh)?;

    let fonts = fonts::prefetch();
    let (sender, lines) = channel::channel();
    spawn_reader(sender)?;
    // EOF before anything was said: nothing to show.
    let Ok((notice, device)) = lines.recv() else {
        return Ok(());
    };

    let surface = compositor.create_surface(&qh);
    let viewport = bind_scaling(&globals, &qh, &surface);
    // Top rather than Overlay: stays below fullscreen games and films.
    // KWin reads the namespace as a window type. Anything it does not know is a normal window
    // and gets KWin's own opening animation on top of ours.
    let layer = shell.create_layer_surface(&qh, surface, Layer::Top, Some("notification"), None);
    layer.set_anchor(Anchor::BOTTOM | Anchor::RIGHT);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);

    fonts.supply();
    let mut app = App {
        registry: RegistryState::new(&globals),
        seats: SeatState::new(&globals, &qh),
        outputs: OutputState::new(&globals, &qh),
        compositor,
        shm,
        pool: None,
        layer,
        viewport,
        pointer: None,
        touch: None,
        finger: None,
        cursor: None,
        card: Card::new(1.0)?,
        view: View::new(&notice, &device),
        notice,
        requested: (0, 0),
        life: None,
        configured: false,
        frame_pending: false,
        dirty: true,
        exit: false,
    };
    // Learns the outputs, so that the first frame is most likely drawn at the right scale.
    queue.roundtrip(&mut app)?;
    let scale = app.guess_scale();
    app.card.set_scale(scale);
    app.card.set_view(&app.view);
    app.resize();

    let mut events = EventLoop::<App>::try_new()?;
    let handle = events.handle();
    WaylandSource::new(conn.clone(), queue)
        .insert(handle.clone())
        .map_err(|e| e.error)
        .context("wayland source")?;
    handle
        .insert_source(lines, |event, _, app: &mut App| match event {
            channel::Event::Msg((notice, device)) => app.update(notice, &device),
            channel::Event::Closed => app.close(),
        })
        .map_err(|e| e.error)
        .context("stdin source")?;

    let mut first = true;
    while !app.exit {
        app.draw(&qh)?;
        if first && app.life.is_some() {
            first = false;
            conn.flush()?;
            log::debug!("first frame after {:?}", started.elapsed());
        }
        let timeout = app.life.as_ref().and_then(Life::next);
        events.dispatch(timeout, &mut app).context("event loop")?;
        if let Some(life) = &mut app.life {
            life.advance(Instant::now());
            app.exit |= life.gone();
        }
    }
    drop(app);
    let _ = conn.flush();
    Ok(())
}

fn bind_scaling(
    globals: &GlobalList,
    qh: &QueueHandle<App>,
    surface: &wl_surface::WlSurface,
) -> Option<(WpViewport, WpFractionalScaleV1)> {
    let viewporter: WpViewporter = globals.bind(qh, 1..=1, Scaling).ok()?;
    let manager: WpFractionalScaleManagerV1 = globals.bind(qh, 1..=1, Scaling).ok()?;
    Some((
        viewporter.get_viewport(surface, qh, Scaling),
        manager.get_fractional_scale(surface, qh, Scaling),
    ))
}

impl App {
    /// The compositor names the scale only once the surface is on an output. Until then,
    /// take the largest one around: with one screen, or equal ones, it is right.
    fn guess_scale(&self) -> f32 {
        let scale = |output| {
            let info = self.outputs.info(&output)?;
            if self.viewport.is_none() {
                return Some(info.scale_factor as f32);
            }
            let mode = info.modes.iter().find(|m| m.current)?.dimensions;
            let logical = info.logical_size?;
            // Longest sides, so rotation does not matter.
            let ratio = mode.0.max(mode.1) as f32 / logical.0.max(logical.1).max(1) as f32;
            Some((ratio * 120.0).round() / 120.0)
        };
        let largest = self.outputs.outputs().filter_map(scale).fold(1.0, f32::max);
        largest.min(4.0)
    }

    fn rescale(&mut self, scale: f32) {
        self.card.set_scale(scale);
        self.resize();
    }

    fn update(&mut self, notice: Notice, device: &DeviceState) {
        let view = View::new(&notice, device);
        // The same notice again is only fresh data and does not keep the card up longer.
        if notice != self.notice {
            if let Some(life) = &mut self.life {
                life.renew(view.linger());
            }
            self.notice = notice;
        }
        if view != self.view {
            self.card.set_view(&view);
            self.view = view;
            self.resize();
        }
    }

    fn close(&mut self) {
        match &mut self.life {
            Some(life) => life.close(),
            None => self.exit = true,
        }
    }

    /// Asks the compositor for the size the card needs now.
    fn resize(&mut self) {
        let (w, h) = self.card.surface_size();
        if self.requested == (w, h) {
            return;
        }
        self.requested = (w, h);
        self.layer.set_size(w, h);
        // Only the card takes clicks, not the margin around it.
        if let Ok(region) = Region::new(&self.compositor) {
            let (x, y, w, h) = self.card.bounds();
            region.add(x, y, w, h);
            self.layer
                .wl_surface()
                .set_input_region(Some(region.wl_region()));
        }
        self.layer.commit();
    }

    fn draw(&mut self, qh: &QueueHandle<Self>) -> anyhow::Result<()> {
        if !self.configured || self.frame_pending {
            return Ok(());
        }
        self.dirty |= self.card.render();
        let linger = self.view.linger();
        let life = self
            .life
            .get_or_insert_with(|| Life::new(Instant::now(), linger));
        if !self.dirty && !life.moving() {
            return Ok(());
        }
        let presence = life.presence();
        self.dirty = false;

        let (w, h) = self.card.size;
        let pool = match &mut self.pool {
            Some(pool) => pool,
            // Room for two frames.
            none => none.insert(SlotPool::new((w * h * 8) as usize, &self.shm)?),
        };
        let (buffer, canvas) =
            pool.create_buffer(w as i32, h as i32, w as i32 * 4, wl_shm::Format::Argb8888)?;
        let slide = SLIDE * self.card.scale() * (1.0 - presence);
        blit(
            &self.card.pixels,
            canvas,
            w as usize,
            slide.round() as usize,
            presence,
        );

        let surface = self.layer.wl_surface();
        match &self.viewport {
            Some((viewport, _)) => {
                viewport.set_destination(self.requested.0 as i32, self.requested.1 as i32)
            }
            None => surface.set_buffer_scale(self.card.scale() as i32),
        }
        surface.damage_buffer(0, 0, w as i32, h as i32);
        surface.frame(qh, FrameCallbackData(surface.clone()));
        buffer.attach_to(surface)?;
        self.layer.commit();
        self.frame_pending = true;
        Ok(())
    }

    fn press(&mut self, press: Option<Press>) {
        // A second click while the card fades out must not count.
        if self.life.as_ref().is_none_or(Life::closing) {
            return;
        }
        match press {
            None => return,
            Some(Press::Dismiss) => {}
            Some(Press::Accept) => {
                if let Some(action) = &self.view.action {
                    crate::send(&action.command);
                }
            }
        }
        self.close();
    }

    fn hover(&mut self, on: bool) {
        if let Some(life) = &mut self.life {
            life.advance(Instant::now());
            life.hover(on);
        }
    }

    fn update_cursor(&mut self, conn: &Connection) {
        let icon = if self.card.over_button() {
            CursorIcon::Pointer
        } else {
            CursorIcon::Default
        };
        if self.cursor != Some(icon)
            && let Some(pointer) = &self.pointer
        {
            match pointer.set_cursor(conn, icon) {
                Ok(()) => self.cursor = Some(icon),
                Err(e) => log::debug!("cursor: {e}"),
            }
        }
    }
}

/// Copies the card into a Wayland buffer (BGRA bytes), moved right by `slide` pixels and faded.
fn blit(
    pixels: &[PremultipliedRgbaColor],
    canvas: &mut [u8],
    width: usize,
    slide: usize,
    presence: f32,
) {
    let slide = slide.min(width);
    let alpha = (presence * 256.0) as u32;
    let fade = |c: u8| ((c as u32 * alpha) >> 8) as u8;
    for (from, to) in pixels
        .chunks_exact(width)
        .zip(canvas.chunks_exact_mut(width * 4))
    {
        let (gap, to) = to.split_at_mut(slide * 4);
        gap.fill(0);
        for (p, out) in from.iter().zip(to.as_chunks_mut::<4>().0) {
            *out = [fade(p.blue), fade(p.green), fade(p.red), fade(p.alpha)];
        }
    }
}

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        factor: i32,
    ) {
        if self.viewport.is_none() {
            self.rescale(factor.max(1) as f32);
        }
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {
        self.frame_pending = false;
    }
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl LayerShellHandler for App {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.exit = true;
    }
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &LayerSurface,
        _: LayerSurfaceConfigure,
        _: u32,
    ) {
        self.configured = true;
        self.dirty = true;
    }
}

impl PointerHandler for App {
    fn pointer_frame(
        &mut self,
        conn: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            if &event.surface != self.layer.wl_surface() {
                continue;
            }
            match event.kind {
                PointerEventKind::Enter { .. } => {
                    self.cursor = None;
                    self.hover(true);
                    self.card.pointer_moved(event.position);
                }
                PointerEventKind::Leave { .. } => {
                    self.hover(false);
                    self.card.pointer_left();
                    continue;
                }
                PointerEventKind::Motion { .. } => self.card.pointer_moved(event.position),
                PointerEventKind::Press {
                    button: BTN_LEFT, ..
                } => {
                    self.card.pointer_button(event.position, true);
                }
                PointerEventKind::Release {
                    button: BTN_LEFT, ..
                } => {
                    let press = self.card.pointer_button(event.position, false);
                    self.press(press);
                }
                _ => {}
            }
            self.update_cursor(conn);
        }
    }
}

/// One finger at a time, treated as a pointer.
impl TouchHandler for App {
    fn down(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: u32,
        _: u32,
        _: wl_surface::WlSurface,
        id: i32,
        position: (f64, f64),
    ) {
        if self.finger.is_none() {
            self.finger = Some((id, position));
            self.hover(true);
            self.card.pointer_button(position, true);
        }
    }
    fn up(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: u32,
        _: u32,
        id: i32,
    ) {
        if let Some((_, position)) = self.finger.take_if(|f| f.0 == id) {
            let press = self.card.pointer_button(position, false);
            self.card.pointer_left();
            self.hover(false);
            self.press(press);
        }
    }
    fn motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: u32,
        id: i32,
        position: (f64, f64),
    ) {
        if let Some(finger) = self.finger.as_mut().filter(|f| f.0 == id) {
            finger.1 = position;
            self.card.pointer_moved(position);
        }
    }
    fn shape(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: i32,
        _: f64,
        _: f64,
    ) {
    }
    fn orientation(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_touch::WlTouch,
        _: i32,
        _: f64,
    ) {
    }
    fn cancel(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_touch::WlTouch) {
        if self.finger.take().is_some() {
            self.card.pointer_left();
            self.hover(false);
        }
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        match capability {
            Capability::Pointer if self.pointer.is_none() => {
                let surface = self.compositor.create_surface(qh);
                let shm = self.shm.wl_shm();
                let theme = ThemeSpec::default();
                self.pointer = self
                    .seats
                    .get_pointer_with_theme::<_, ()>(qh, &seat, shm, surface, theme)
                    .ok();
            }
            Capability::Touch if self.touch.is_none() => {
                self.touch = self.seats.get_touch(qh, &seat).ok();
            }
            _ => {}
        }
    }
    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        capability: Capability,
    ) {
        match capability {
            // No leave event will come any more.
            Capability::Pointer if self.pointer.take().is_some() => {
                self.card.pointer_left();
                self.hover(false);
            }
            Capability::Touch => {
                if let Some(touch) = self.touch.take()
                    && touch.version() >= 3
                {
                    touch.release();
                }
                if self.finger.take().is_some() {
                    self.card.pointer_left();
                    self.hover(false);
                }
            }
            _ => {}
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

/// Tag for the scaling protocols, which smithay-client-toolkit does not cover.
struct Scaling;

impl Dispatch2<WpFractionalScaleV1, App> for Scaling {
    fn event(
        &self,
        app: &mut App,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            app.rescale(scale.clamp(60, 960) as f32 / 120.0);
        }
    }
}

macro_rules! no_events {
    ($($proxy:ty => $event:ty),*) => {$(
        impl Dispatch2<$proxy, App> for Scaling {
            fn event(&self, _: &mut App, _: &$proxy, _: $event, _: &Connection, _: &QueueHandle<App>) {}
        }
    )*};
}
no_events!(
    WpViewport => wp_viewport::Event,
    WpViewporter => wp_viewporter::Event,
    WpFractionalScaleManagerV1 => wp_fractional_scale_manager_v1::Event
);

delegate_registry!(App);
delegate_dispatch2!(App);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blit_swizzles_fades_and_slides() {
        let p = |red, alpha| PremultipliedRgbaColor {
            red,
            green: 20,
            blue: 30,
            alpha,
        };
        let mut out = [9; 8];
        blit(&[p(10, 255), p(11, 255)], &mut out, 2, 0, 1.0);
        assert_eq!(out, [30, 20, 10, 255, 30, 20, 11, 255]);
        blit(&[p(10, 200), p(11, 255)], &mut out, 2, 1, 0.5);
        assert_eq!(out, [0, 0, 0, 0, 15, 10, 5, 100]);
        blit(&[p(10, 200), p(11, 255)], &mut out, 2, 7, 1.0);
        assert_eq!(out, [0; 8]);
    }
}
