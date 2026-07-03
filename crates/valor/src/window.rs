//! A live window that displays a painted [`Canvas`] and scrolls it.
//!
//! CPU-presented via softbuffer (the canvas is already a CPU framebuffer), so no
//! GPU setup is needed. Arrow / Page keys scroll; Esc or the close button quits.

use std::num::NonZeroU32;
use std::rc::Rc;

use rewrite_paint::Canvas;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, KeyEvent, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{Key, NamedKey};
use winit::window::{Window, WindowId};

type Surface = softbuffer::Surface<Rc<Window>, Rc<Window>>;

/// Re-paints the document for a given block scroll offset (px), returning a
/// fresh full-document canvas with `position: fixed`/`sticky` elements
/// repositioned for that scroll. `None` → a static canvas (no re-layout).
type Repaint = Box<dyn FnMut(u32) -> Canvas>;

/// Advances the animation clock to the given document time (ms since the
/// window opened) and re-paints. Returns `Some(canvas)` when anything moved
/// (or a final settle frame), `None` once all transitions/animations are done
/// — the loop then stops scheduling frames until another event arrives.
type Animate = Box<dyn FnMut(f64) -> Option<Canvas>>;

struct App {
    canvas: Canvas,
    view_w: u32,
    view_h: u32,
    scroll: u32,
    window: Option<Rc<Window>>,
    surface: Option<Surface>,
    /// When set, scrolling re-lays-out + re-paints so fixed/sticky update.
    repaint: Option<Repaint>,
    /// When set, CSS transitions/animations drive per-frame re-paints: each
    /// frame advances the shared animation clock (see
    /// `LayoutState::advance_clock`) and repaints while anything is running.
    animate: Option<Animate>,
    /// Document time origin for the animation clock.
    start: std::time::Instant,
}

impl App {
    fn max_scroll(&self) -> u32 {
        self.canvas.height.saturating_sub(self.view_h)
    }

    fn redraw(&mut self) {
        let Some(surface) = self.surface.as_mut() else {
            return;
        };
        let (Some(w), Some(h)) = (NonZeroU32::new(self.view_w), NonZeroU32::new(self.view_h))
        else {
            return;
        };
        if surface.resize(w, h).is_err() {
            return;
        }
        let Ok(mut buf) = surface.buffer_mut() else {
            return;
        };
        let (vw, vh, cw, ch) = (
            self.view_w,
            self.view_h,
            self.canvas.width,
            self.canvas.height,
        );
        let data = &self.canvas.data;
        for y in 0..vh {
            let src_y = y + self.scroll;
            for x in 0..vw {
                let pixel = if src_y < ch && x < cw {
                    let i = ((src_y * cw + x) * 4) as usize;
                    ((data[i] as u32) << 16) | ((data[i + 1] as u32) << 8) | (data[i + 2] as u32)
                } else {
                    0x00ff_ffff // white outside the document
                };
                buf[(y * vw + x) as usize] = pixel;
            }
        }
        let _ = buf.present();
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("Valor")
            .with_inner_size(LogicalSize::new(self.view_w, self.view_h));
        let window = Rc::new(event_loop.create_window(attrs).expect("create window"));
        let context = softbuffer::Context::new(window.clone()).expect("softbuffer context");
        let surface = Surface::new(&context, window.clone()).expect("softbuffer surface");
        self.surface = Some(surface);
        self.window = Some(window.clone());
        window.request_redraw();
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::RedrawRequested => self.redraw(),
            WindowEvent::KeyboardInput {
                event:
                    KeyEvent {
                        logical_key,
                        state: ElementState::Pressed,
                        ..
                    },
                ..
            } => {
                let max = self.max_scroll();
                let line = 60u32;
                let prev = self.scroll;
                match logical_key {
                    Key::Named(NamedKey::Escape) => {
                        event_loop.exit();
                        return;
                    }
                    Key::Named(NamedKey::ArrowDown) => self.scroll = (self.scroll + line).min(max),
                    Key::Named(NamedKey::ArrowUp) => self.scroll = self.scroll.saturating_sub(line),
                    Key::Named(NamedKey::PageDown) => {
                        self.scroll = (self.scroll + self.view_h).min(max);
                    }
                    Key::Named(NamedKey::PageUp) => {
                        self.scroll = self.scroll.saturating_sub(self.view_h);
                    }
                    Key::Named(NamedKey::Home) => self.scroll = 0,
                    Key::Named(NamedKey::End) => self.scroll = max,
                    _ => return,
                }
                if self.scroll != prev {
                    // Re-lay-out + re-paint for the new scroll so `position:
                    // fixed`/`sticky` elements reposition (the resolver only
                    // recomputes the scroll-dependent offsets). The blit below
                    // still applies the bitmap scroll, so normal content scrolls
                    // while fixed/sticky stay pinned/clamped in document space.
                    if let Some(repaint) = self.repaint.as_mut() {
                        self.canvas = repaint(self.scroll);
                    }
                    if let Some(w) = &self.window {
                        w.request_redraw();
                    }
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        use winit::event_loop::ControlFlow;
        let Some(animate) = self.animate.as_mut() else {
            return;
        };
        let now_ms = self.start.elapsed().as_secs_f64() * 1000.0;
        if let Some(canvas) = animate(now_ms) {
            self.canvas = canvas;
            if let Some(window) = &self.window {
                window.request_redraw();
            }
            // ~60 fps while transitions/animations run.
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                std::time::Instant::now() + std::time::Duration::from_millis(16),
            ));
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }
}

/// Open a window showing `canvas`, with a `view_w`×`view_h` viewport. Blocks
/// until the window is closed. Static: scrolling just pans the bitmap.
pub fn run(canvas: Canvas, view_w: u32, view_h: u32) {
    run_with(canvas, view_w, view_h, None, None);
}

/// As [`run`], but `repaint` re-lays-out + re-paints on each scroll so
/// `position: fixed`/`sticky` elements update live, and `animate` (when set)
/// drives the CSS transition/animation clock each frame.
pub fn run_dynamic(
    canvas: Canvas,
    view_w: u32,
    view_h: u32,
    repaint: Repaint,
    animate: Option<Animate>,
) {
    run_with(canvas, view_w, view_h, Some(repaint), animate);
}

fn run_with(
    canvas: Canvas,
    view_w: u32,
    view_h: u32,
    repaint: Option<Repaint>,
    animate: Option<Animate>,
) {
    let event_loop = EventLoop::new().expect("event loop");
    let mut app = App {
        canvas,
        view_w,
        view_h,
        scroll: 0,
        window: None,
        surface: None,
        repaint,
        animate,
        start: std::time::Instant::now(),
    };
    let _ = event_loop.run_app(&mut app);
}
