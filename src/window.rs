use crate::{
    compositor::{Display, SCALE_BASELINE},
    core::Properties,
    scheme::TilePosition,
    window_order::WindowZOrder,
};
use orbclient::{
    Color, Event, Renderer, WindowFlag, WindowFlags,
    image::{Image, ImageAligned, ImageRoiMut},
    rect::{Rect, RectAlignment, RectEdge},
};
use orbfont::Font;

use std::cmp::{max, min};
use std::collections::VecDeque;

use std::rc::Rc;

use crate::config::Config;

#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct WindowId(pub usize);

/// Where window decorations are drawn: the display (CPU compositing) or an
/// image of the title bar alone (GPU compositing uploads it as a texture).
pub trait Canvas {
    fn rect(&mut self, rect: &Rect, color: Color);
    fn roi_mut(&mut self, rect: &Rect) -> ImageRoiMut<'_>;
}

impl Canvas for Display {
    fn rect(&mut self, rect: &Rect, color: Color) {
        Display::rect(self, rect, color)
    }
    fn roi_mut(&mut self, rect: &Rect) -> ImageRoiMut<'_> {
        Display::roi_mut(self, rect)
    }
}

/// An image standing for the screen area that starts at (x, y).
struct OffsetCanvas<'a> {
    image: &'a mut Image,
    x: i32,
    y: i32,
}

impl Canvas for OffsetCanvas<'_> {
    fn rect(&mut self, rect: &Rect, color: Color) {
        self.image.rect(
            rect.left() - self.x,
            rect.top() - self.y,
            rect.width(),
            rect.height(),
            color,
        );
    }
    fn roi_mut(&mut self, rect: &Rect) -> ImageRoiMut<'_> {
        self.image.roi_mut(&rect.translate(-self.x, -self.y))
    }
}

pub struct Window {
    pub x: i32,
    pub y: i32,
    pub h: u32,
    pub w: u32,
    pub scale: u32,
    pub resizing: bool,
    pub factored_scale: u32,
    pub title: String,
    pub asynchronous: bool,
    borderless: bool,
    pub hidden: bool,
    pub resizable: bool,
    pub scalable: bool,
    transparent: bool,
    pub unclosable: bool,
    pub zorder: WindowZOrder,
    pub restore: Option<(Rect, TilePosition)>,
    image: ImageAligned,
    image_shadow: ImageAligned,
    title_image: Image,
    title_image_unfocused: Image,
    pub events: VecDeque<Event>,
    pub notified_read: bool,
    pub mouse_cursor: bool,
    pub mouse_grab: bool,
    pub mouse_relative: bool,
    pub maps: usize,
    /// Images replaced by a resize while a client still held a mapping of
    /// them. The client keeps writing through the old mapping (Mesa's window
    /// wrapper, orbclient); freeing them would let those writes land in memory
    /// Orbital has reused (heap corruption, seen as Orbital dying when a
    /// second window appeared next to the resized/maximized COSMIC window).
    retired_images: Vec<(ImageAligned, ImageAligned)>,
    /// GPU compositing: what changed in the image since it was last
    /// uploaded (image coordinates), and the cached title bar.
    gpu_dirty: Option<Rect>,
    /// B2: the dma-buf slot the client presented last (None: the window shows its shared image).
    pub dmabuf: Option<usize>,
    pub dmabuf_alpha: bool,
    gpu_chrome: Image,
    gpu_chrome_key: Option<(bool, String, u32, u32)>,

    config: Rc<Config>,
}

const TITLE_HEIGHT: u32 = 28;
const TITLE_TEXT_HEIGHT: u32 = 16;
const BORDER_WIDTH: u32 = 8;
const CORNER_RESIZE_SIZE: u32 = 20;

impl Window {
    // TODO Consider creating Rect for the title area, max and close areas and removing a lot
    // of the inline size calculations below
    pub fn new(x: i32, y: i32, w: u32, h: u32, scale: u32, config: Rc<Config>) -> Window {
        Window {
            x,
            y,
            w,
            h,
            resizing: false,
            scale,
            factored_scale: SCALE_BASELINE,
            title: String::new(),
            asynchronous: false,
            borderless: false,
            hidden: false,
            resizable: false,
            transparent: false,
            scalable: false,
            unclosable: false,
            zorder: WindowZOrder::Normal,
            restore: None,
            // TODO: get a system constant for the page size
            image: ImageAligned::new(w, h, 4096), // Ensure that image data is page aligned at beginning and end
            image_shadow: ImageAligned::new(w, h, 4096), // Ensure that image data is page aligned at beginning and end
            title_image: Image::new(0, 0),
            title_image_unfocused: Image::new(0, 0),
            events: VecDeque::new(),
            notified_read: false,
            mouse_cursor: true,
            mouse_grab: false,
            mouse_relative: false,
            maps: 0,
            retired_images: Vec::new(),
            gpu_dirty: Some(Rect::new(0, 0, w, h)),
            dmabuf: None,
            dmabuf_alpha: false,
            gpu_chrome: Image::new(0, 0),
            gpu_chrome_key: None,
            config,
        }
    }

    pub fn width(&self) -> u32 {
        self.w
    }

    pub fn height(&self) -> u32 {
        self.h
    }

    pub fn image_width(&self) -> u32 {
        self.image.width()
    }

    pub fn image_height(&self) -> u32 {
        self.image.height()
    }
    pub fn iwidth(&self) -> i32 {
        self.w as i32
    }

    pub fn iheight(&self) -> i32 {
        self.h as i32
    }

    pub fn rect(&self) -> Rect {
        if self.hidden {
            Rect::new(self.x, self.y, 0, 0)
        } else {
            Rect::new(self.x, self.y, self.width(), self.height())
        }
    }

    pub fn image_rect(&self) -> Rect {
        if self.hidden {
            Rect::new(0, 0, 0, 0)
        } else {
            Rect::new(0, 0, self.image.width(), self.image.height())
        }
    }

    pub fn title_rect(&self) -> Rect {
        if self.borderless || self.hidden {
            Rect::new(self.x, self.y, 0, 0)
        } else {
            self.rect()
                .edge(0, TITLE_HEIGHT * self.scale, RectEdge::Top)
        }
    }

    pub fn cascade_rect(&self) -> Rect {
        self.title_rect().resize(32, 32, RectAlignment::TopLeft)
    }

    pub fn border_rect(&self, edge: RectEdge) -> Rect {
        if self.resizable {
            self.rect().edge(0, BORDER_WIDTH * self.scale, edge)
        } else {
            Rect::default()
        }
    }

    pub fn bottom_corner_rect(&self, edge: RectEdge) -> Rect {
        if !self.resizable {
            return Rect::default();
        }

        let size = CORNER_RESIZE_SIZE * self.scale;
        let rect = self.rect();

        let x = match edge {
            RectEdge::Left => rect.left().saturating_sub_unsigned(size / 2),
            RectEdge::Right => rect.right().saturating_sub_unsigned(size / 2),
            _ => return Rect::default(),
        };

        let y = rect.bottom().saturating_sub_unsigned(size / 2);

        Rect::new(x, y, size, size)
    }

    pub fn max_contains(&self, x: i32, y: i32) -> bool {
        !self.borderless && self.btn_contains(x, y, 2)
    }

    pub fn close_contains(&self, x: i32, y: i32) -> bool {
        !self.borderless && self.btn_contains(x, y, 1)
    }

    fn btn_contains(&self, x: i32, y: i32, nth: u32) -> bool {
        x >= self.x.saturating_add_unsigned(max(
            6 * self.scale,
            self.width().saturating_sub(18 * nth * self.scale),
        )) && y >= self.y.saturating_sub_unsigned(TITLE_HEIGHT * self.scale)
            && x < self
                .x
                .saturating_add_unsigned(self.width().saturating_sub(18 * (nth - 1) * self.scale))
            && y < self.y
    }

    pub fn draw_title(
        &self,
        display: &mut impl Canvas,
        rect: &Rect,
        focused: bool,
        window_max: &Image,
        window_close: &Image,
    ) {
        let bar_color = Color::from(self.config.bar_color);
        let bar_highlight_color = Color::from(self.config.bar_highlight_color);

        let title_rect = self.title_rect();
        let title_intersect = rect.intersection(&title_rect);
        if !title_intersect.is_empty() {
            let scale = self.scale as i32;
            display.rect(
                &title_intersect,
                if focused {
                    bar_highlight_color
                } else {
                    bar_color
                },
            );

            let mut x = self.x + 6 * scale;
            let w = max(self.x + 6 * scale, self.x + self.iwidth() - 18 * scale) - x;
            if w > 0 {
                let title_image = if focused {
                    &self.title_image
                } else {
                    &self.title_image_unfocused
                };
                let image_rect = Rect::new(
                    x,
                    title_rect.top() + 6 * scale,
                    min(w as u32, title_image.width()),
                    title_image.height(),
                );
                let image_intersect = rect.intersection(&image_rect);
                if !image_intersect.is_empty() {
                    display
                        .roi_mut(&image_intersect)
                        .blend(&title_image.roi(
                            &image_intersect.translate(-image_rect.left(), -image_rect.top()),
                        ));
                }
            }

            if self.resizable {
                x = max(self.x + 6, self.x + self.iwidth() - 36 * scale);
                if x + 36 * scale <= self.x + self.iwidth() {
                    let image_rect = Rect::new(
                        x,
                        title_rect.top() + 7 * scale,
                        window_max.width(),
                        window_max.height(),
                    );
                    let image_intersect = rect.intersection(&image_rect);
                    if !image_intersect.is_empty() {
                        display.roi_mut(&image_intersect).blend(&window_max.roi(
                            &image_intersect.translate(-image_rect.left(), -image_rect.top()),
                        ));
                    }
                }
            }

            if !self.unclosable {
                x = max(self.x + 6 * scale, self.x + self.iwidth() - 18 * scale);
                if x + 18 * scale <= self.x + self.iwidth() {
                    let image_rect = Rect::new(
                        x,
                        title_rect.top() + 7 * scale as i32,
                        window_close.width(),
                        window_close.height(),
                    );
                    let image_intersect = rect.intersection(&image_rect);
                    if !image_intersect.is_empty() {
                        display.roi_mut(&image_intersect).blend(&window_close.roi(
                            &image_intersect.translate(-image_rect.left(), -image_rect.top()),
                        ));
                    }
                }
            }
        }
    }

    pub fn draw(&self, display: &mut Display, rect: &Rect) {
        let self_rect = self.rect();
        let intersect = self_rect.intersection(rect);
        if !intersect.is_empty() {
            let window_rect = intersect.translate(-self_rect.left(), -self_rect.top());
            let image_rect = window_rect.intersection(&self.image_rect());

            if image_rect.right() < window_rect.right() {
                display.rect(
                    &intersect.edge(window_rect.width() - image_rect.width(), 0, RectEdge::Right),
                    Color::BLACK,
                );
            }
            if image_rect.bottom() < window_rect.bottom() {
                display.rect(
                    &intersect.edge(
                        window_rect.height() - image_rect.height(),
                        0,
                        RectEdge::Bottom,
                    ),
                    Color::BLACK,
                );
            }
            if self.transparent {
                // using "image_shadow" which is copied from "handle_window_sync"
                display
                    .roi_mut(&intersect)
                    .blend(&self.image_shadow.roi(&image_rect));
            } else {
                display
                    .roi_mut(&intersect)
                    .blit(&self.image.roi(&image_rect));
            }
        }
    }

    /// GPU compositing counterpart of draw_title + draw: the title bar (drawn
    /// by the CPU into an image when it changes) and the contents, uploaded
    /// where they changed. (ox, oy) is the output's screen origin.
    pub fn draw_gpu(
        &mut self,
        gpu: &mut crate::gpu::Gpu,
        id: WindowId,
        focused: bool,
        (ox, oy): (i32, i32),
        window_max: &Image,
        window_close: &Image,
    ) {
        if self.hidden {
            return;
        }
        let title_rect = self.title_rect();
        if !title_rect.is_empty() {
            let key = (focused, self.title.clone(), title_rect.width(), self.scale);
            let changed = self.gpu_chrome_key.as_ref() != Some(&key)
                || !gpu.has_image(crate::gpu::Key::Chrome(id.0));
            if changed {
                let mut image = Image::new(title_rect.width(), title_rect.height());
                let mut canvas = OffsetCanvas {
                    image: &mut image,
                    x: title_rect.left(),
                    y: title_rect.top(),
                };
                self.draw_title(&mut canvas, &title_rect, focused, window_max, window_close);
                self.gpu_chrome = image;
                self.gpu_chrome_key = Some(key);
            }
            gpu.image(
                crate::gpu::Key::Chrome(id.0),
                self.gpu_chrome.data(),
                self.gpu_chrome.width(),
                self.gpu_chrome.height(),
                changed,
                &title_rect.translate(-ox, -oy),
            );
        }

        let (iw, ih) = (self.image.width(), self.image.height());
        // Window area the image does not cover (mid-resize): black, as draw().
        if iw < self.w {
            gpu.fill(
                &Rect::new(self.x + iw as i32 - ox, self.y - oy, self.w - iw, self.h),
                Color::BLACK,
            );
        }
        if ih < self.h {
            gpu.fill(
                &Rect::new(self.x - ox, self.y + ih as i32 - oy, min(iw, self.w), self.h - ih),
                Color::BLACK,
            );
        }
        if let Some(slot) = self.dmabuf {
            let opaque = !(self.transparent || self.dmabuf_alpha);
            if gpu.window_dmabuf(id.0, slot, &Rect::new(self.x - ox, self.y - oy, iw, ih), opaque) {
                return;
            }
        }
        let (src, opaque) = if self.transparent {
            (self.image_shadow.data(), false)
        } else {
            (self.image.data(), true)
        };
        let dirty = self.gpu_dirty.take();
        gpu.window(
            id.0,
            src,
            iw,
            ih,
            dirty,
            &Rect::new(self.x - ox, self.y - oy, iw, ih),
            opaque,
        );
    }

    /// Copies window public image into backbuffer to avoid flickering without V-Sync
    pub fn handle_window_sync(&mut self, damages: &Option<Vec<Rect>>) {
        let damage = match damages {
            Some(damages) => damages.iter().fold(None, |acc: Option<Rect>, d| {
                Some(acc.map_or(*d, |a| a.container(d)))
            }),
            None => Some(Rect::new(0, 0, self.image.width(), self.image.height())),
        };
        if let Some(d) = damage {
            self.gpu_dirty = Some(self.gpu_dirty.map_or(d, |g| g.container(&d)));
        }

        // TODO: Avoid us having us to copy into backbuffer by introducing new flags:
        // - ORBITAL_DOUBLE_BUFFER: use bit flip between using image_shadow and image buffer.
        // - ORBITAL_LIVE_BUFFER: the window promised to us to directly use its image buffer.
        // Right now, we do copy into backbuffer only in transparent window as
        // the issue is coming from softbuffer & iced_wgpu that mutates the main buffer
        // and causes flickering. In theory ORBITAL_DOUBLE_BUFFER should works for iced_wgpu
        // because it is always doing full redraw, while softbuffer alone may not.
        if !self.transparent {
            return;
        }

        if let Some(damages) = damages {
            for damage in damages {
                self.image_shadow
                    .roi_mut(damage)
                    .blit(&self.image.roi(damage));
            }
        } else {
            let rect = self.image_rect();
            self.image_shadow
                .roi_mut(&rect)
                .blit(&self.image.roi(&rect));
        }
    }

    pub fn send_resize_event(&mut self, w: u32, h: u32) {
        // if this fail, it means resize event is underway, don't send again
        if self.w == self.image.width() && self.h == self.image.height() {
            self.resizing = true;
            self.event(
                orbclient::ResizeEvent {
                    height: h,
                    width: w,
                }
                .to_event(),
            );
        }
        self.w = w;
        self.h = h;
    }

    pub fn event(&mut self, event: Event) {
        // Combine or replace the last event for some event types where it improves latency without disrupting logic
        if let Some(last_event) = self.events.back_mut() {
            if last_event.code == event.code {
                match event.code {
                    // Absolute mouse events, window move, window resize, and screen report events can be replaced
                    orbclient::EVENT_MOUSE
                    | orbclient::EVENT_MOVE
                    | orbclient::EVENT_RESIZE
                    | orbclient::EVENT_SCREEN
                    | orbclient::EVENT_SCALE => {
                        *last_event = event;
                        return;
                    }
                    // Relative mouse events and scroll events can be combined with addition
                    orbclient::EVENT_MOUSE_RELATIVE | orbclient::EVENT_SCROLL => {
                        last_event.a += event.a;
                        last_event.b += event.b;
                        return;
                    }
                    // Other events cannot be combined or replaced
                    _ => {}
                }
            }
        }

        // Push event if not combined or replaced
        self.events.push_back(event);
    }

    pub fn map(&mut self) -> &mut [Color] {
        self.image.data_mut()
    }

    pub fn read(&mut self, buf: &mut [Event]) -> usize {
        for (i, event) in buf.iter_mut().enumerate() {
            *event = match self.events.pop_front() {
                Some(item) => item,
                None => return i,
            };
        }
        buf.len()
    }

    pub fn properties(&self) -> Properties<'_> {
        let mut flags = WindowFlags::default();
        if self.asynchronous {
            flags.push(WindowFlag::Async);
        }
        if self.borderless {
            flags.push(WindowFlag::Borderless);
        }
        if self.hidden {
            flags.push(WindowFlag::Hidden);
        }
        if let Some((_, position)) = &self.restore {
            flags.push(WindowFlag::Maximized);
            if matches!(position, TilePosition::FullScreen) {
                flags.push(WindowFlag::Fullscreen);
            }
        }
        if self.resizable {
            flags.push(WindowFlag::Resizable);
        }
        if self.transparent {
            flags.push(WindowFlag::Transparent);
        }
        if self.unclosable {
            flags.push(WindowFlag::Unclosable);
        }
        match self.zorder {
            WindowZOrder::Back => flags.push(WindowFlag::Back),
            WindowZOrder::Normal => {}
            WindowZOrder::Front => flags.push(WindowFlag::Front),
        }
        Properties {
            flags,
            x: self.x,
            y: self.y,
            width: self.image.width(),
            height: self.image.height(),
            title: &self.title,
        }
    }

    pub fn render_title(&mut self, font: &Font) {
        let text_color = self.config.text_color;
        let text_highlight_color = self.config.text_highlight_color;

        let title_render = font.render(&self.title, (TITLE_TEXT_HEIGHT * self.scale) as f32);

        let color_blank = Color::rgba(0, 0, 0, 0);

        self.title_image =
            Image::from_color(title_render.width(), title_render.height(), color_blank);
        self.title_image.mode().set(orbclient::Mode::Overwrite);
        title_render.draw(&mut self.title_image, 0, 0, text_highlight_color.into());

        self.title_image_unfocused =
            Image::from_color(title_render.width(), title_render.height(), color_blank);
        self.title_image_unfocused
            .mode()
            .set(orbclient::Mode::Overwrite);
        title_render.draw(&mut self.title_image_unfocused, 0, 0, text_color.into());
    }

    pub fn set_flag(&mut self, flag: WindowFlag, value: bool) {
        match flag {
            WindowFlag::Async => self.asynchronous = value,
            WindowFlag::Back => {
                self.zorder = if value {
                    WindowZOrder::Back
                } else {
                    WindowZOrder::Normal
                }
            }
            WindowFlag::Front => {
                self.zorder = if value {
                    WindowZOrder::Front
                } else {
                    WindowZOrder::Normal
                }
            }
            WindowFlag::Hidden => self.hidden = value,
            WindowFlag::Borderless => self.borderless = value,
            WindowFlag::Resizable => self.resizable = value,
            WindowFlag::Transparent => self.transparent = value,
            WindowFlag::Scalable => self.scalable = value,
            WindowFlag::Unclosable => self.unclosable = value,
            _ => {
                log::warn!("unknown window flag {:?}", flag);
            }
        }
    }

    /// Called when a client releases a mapping.
    pub fn mapping_released(&mut self) {
        if self.maps > 0 {
            self.maps -= 1;
        }
        if self.maps == 0 {
            self.retired_images.clear();
        }
    }

    pub fn set_size(&mut self, w: u32, h: u32) {
        if self.maps > 0 {
            log::warn!("resized while {} mapping(s) still held", self.maps);
        }

        //TODO: Invalidate old mappings
        let mut new_image = ImageAligned::new(w, h, 4096);
        let mut new_image_shadow = ImageAligned::new(w, h, 4096);
        let new_rect = Rect::new(0, 0, w, h);

        let rect = Rect::new(0, 0, self.image.width(), self.image.height());
        let intersect = new_rect.intersection(&rect);
        if !intersect.is_empty() {
            new_image
                .roi_mut(&intersect)
                .blit(&self.image.roi(&intersect));
            new_image_shadow
                .roi_mut(&intersect)
                .blit(&self.image_shadow.roi(&intersect));
        }

        let old_image = std::mem::replace(&mut self.image, new_image);
        let old_shadow = std::mem::replace(&mut self.image_shadow, new_image_shadow);
        if self.maps > 0 {
            // keep the memory alive until the last mapping is released
            self.retired_images.push((old_image, old_shadow));
        }
        self.gpu_dirty = Some(Rect::new(0, 0, w, h));

        // if window is resizing, caller must send resize event to avoid
        // this being conflicted with user manually resizing the window
        if !self.resizing {
            self.w = w;
            self.h = h;
        }
    }
}

#[cfg(test)]
mod test {
    use crate::config::Config;
    use crate::window::Window;
    use orbclient::{Color, Event};
    use std::rc::Rc;

    // create a default config that can be used to create Windows for testing
    // TODO implement or derive Default for orbclient::Color and then just use Config::default()
    fn test_config() -> Config {
        Config {
            cursor: String::default(),
            bottom_left_corner: String::default(),
            bottom_right_corner: String::default(),
            bottom_side: String::default(),
            left_side: String::default(),
            right_side: String::default(),
            window_max: String::default(),
            window_max_unfocused: String::default(),
            window_close: String::default(),
            window_close_unfocused: String::default(),

            background_color: Color::rgba(1, 2, 3, 200).into(),
            bar_color: Color::rgba(1, 2, 3, 200).into(),
            bar_highlight_color: Color::rgba(1, 2, 3, 200).into(),
            text_color: Color::rgba(1, 2, 3, 200).into(),
            text_highlight_color: Color::rgba(1, 2, 3, 200).into(),
        }
    }

    #[test]
    fn read_limited_to_buffer_size() {
        // create a test Window
        let dummy_config = test_config();
        let mut window = Window::new(0, 0, 100, 100, 1, Rc::new(dummy_config));

        // Add three events to the window's queue of events
        let mut event_1 = Event::new();
        event_1.code = 1;
        window.events.push_back(event_1);
        let mut event_2 = Event::new();
        event_2.code = 2;
        window.events.push_back(event_2);
        let mut event_3 = Event::new();
        event_3.code = 3;
        window.events.push_back(event_3);

        // Our buffer (elements must be initialized!) will only have a length of 2
        let mut buf: Vec<Event> = vec![Event::new(), Event::new()]; // code = 0
        assert_eq!(
            buf.as_mut_slice().len(),
            2,
            "Buffer is not of length 2 as expected"
        );

        // let's try and read three events from the queue into the buffer of size two
        assert_eq!(
            window.read(buf.as_mut_slice()),
            2,
            "Did not read two events as expected"
        );
        // we should not crash with an indexing error beyond the length of the vectors/slices passed to read()

        // buf contains the correct events in the correct order
        let code = buf[0].code; // avoid misaligned access for packed Event :-(
        assert_eq!(code, 1);
        let code = buf[1].code; // avoid misaligned access for packed Event :-(
        assert_eq!(code, 2);
    }

    #[test]
    fn read_limited_to_available_events() {
        // create a test Window
        let dummy_config = test_config();
        let mut window = Window::new(0, 0, 100, 100, 1, Rc::new(dummy_config));

        // Add two events to the window's queue of events
        let mut event_1 = Event::new();
        event_1.code = 1;
        window.events.push_back(event_1);
        let mut event_2 = Event::new();
        event_2.code = 2;
        window.events.push_back(event_2);

        // Our buffer (elements must be initialized!) will have a length of 4
        let mut buf: Vec<Event> = vec![Event::new(), Event::new(), Event::new(), Event::new()];
        assert_eq!(
            buf.as_mut_slice().len(),
            4,
            "Buffer is not of length 4 as expected"
        );

        // let's try and read 2 events from the queue into the buffer
        assert_eq!(
            window.read(buf.as_mut_slice()),
            2,
            "Did not read two events as expected"
        );
        // we should not panic with an indexing error beyond the length of the windows event queue

        // buf contains the correct events in the correct order
        let code = buf[0].code; // avoid misaligned access for packed Event :-(
        assert_eq!(code, 1);
        let code = buf[1].code; // avoid misaligned access for packed Event :-(
        assert_eq!(code, 2);
    }

    #[test]
    fn read_empty_queue_returns_zero() {
        // create a test Window
        let dummy_config = test_config();
        let mut window = Window::new(0, 0, 100, 100, 1, Rc::new(dummy_config));

        // Our buffer (elements must be initialized!) will have a length of 2
        let mut buf: Vec<Event> = vec![Event::new(), Event::new()];
        assert_eq!(
            buf.as_mut_slice().len(),
            2,
            "Buffer is not of length 2 as expected"
        );

        // let's try and read events from the empty queue into the buffer
        assert_eq!(
            window.read(buf.as_mut_slice()),
            0,
            "Did not expect to read any events"
        );
    }
}
