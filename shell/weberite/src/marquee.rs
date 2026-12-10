use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use fluxemu_frontend::notification::Notification;
use tracing::Level;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{Document, Element, HtmlElement};

const MARQUEE_ID: &str = "notification-marquee";
const SCROLL_DISTANCE_PROPERTY: &str = "--scroll-distance";
const SCROLL_SPEED: f32 = 150.0;
const MAXIMUM_ENTRIES: usize = 128;

fn badge_variant(level: Level) -> &'static str {
    match level {
        Level::ERROR => "danger",
        Level::WARN => "warning",
        Level::INFO | Level::DEBUG | Level::TRACE => "secondary",
    }
}

struct Entry {
    element: HtmlElement,
    end: Instant,
}

pub struct NotificationMarquee {
    document: Document,
    marquee: Element,
    entries: VecDeque<Entry>,
    next_start: Option<Instant>,
}

impl NotificationMarquee {
    pub fn new() -> Result<Self, JsValue> {
        let document = web_sys::window()
            .and_then(|window| window.document())
            .ok_or("This environment has no document")?;

        let marquee = document
            .get_element_by_id(MARQUEE_ID)
            .ok_or("This page has no notification marquee")?;

        Ok(Self {
            document,
            marquee,
            entries: VecDeque::default(),
            next_start: None,
        })
    }

    pub fn push(&mut self, notification: &Notification) -> Result<(), JsValue> {
        if self.entries.len() >= MAXIMUM_ENTRIES {
            return Ok(());
        }

        let element = self
            .document
            .create_element("div")?
            .dyn_into::<HtmlElement>()?;

        let level = self.document.create_element("span")?;
        level.set_class_name("badge");
        level.set_attribute("data-variant", badge_variant(notification.level))?;
        level.set_text_content(Some(notification.level.as_str()));
        element.append_child(&level)?;

        let message = self.document.create_element("small")?;
        message.set_class_name("text-light");
        message.set_text_content(Some(&notification.message));
        element.append_child(&message)?;

        self.marquee.append_child(&element)?;

        let width = element.offset_width() as f32;
        let distance = self.marquee.client_width() as f32 + width;
        let duration = Duration::from_secs_f32(distance / SCROLL_SPEED);

        let now = Instant::now();
        let start = self
            .next_start
            .map_or(now, |next_start| next_start.max(now));
        let delay = start - now;

        let style = element.style();
        style.set_property(SCROLL_DISTANCE_PROPERTY, &format!("{distance}px"))?;
        style.set_property(
            "animation",
            &format!(
                "notification-scroll {}s linear {}s both",
                duration.as_secs_f32(),
                delay.as_secs_f32()
            ),
        )?;

        self.next_start = Some(start + Duration::from_secs_f32(width / SCROLL_SPEED));
        self.entries.push_back(Entry {
            element,
            end: start + duration,
        });

        Ok(())
    }

    pub fn remove_finished(&mut self) {
        let now = Instant::now();

        while let Some(entry) = self.entries.pop_front_if(|entry| entry.end <= now) {
            entry.element.remove();
        }
    }
}
