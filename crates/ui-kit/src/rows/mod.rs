//! Settings rows: the thing a page is made of.
//!
//! A page declares a list of [`Card`]s, each holding [`Row`]s. One layout
//! pass ([`layout::layout_page`]) turns that into rectangles, and paint,
//! hit-testing and keyboard traversal all read those same rectangles.
//! Nothing downstream computes a rect of its own, so what is drawn, what
//! is clickable, and what Tab reaches cannot drift apart — the rule the
//! shell already follows for its bar regions and Quick Settings controls.

pub mod dropdown;
pub mod input;
pub mod layout;
pub mod paint;

/// The control on the right-hand side of a row.
#[derive(Clone, Debug, PartialEq)]
pub enum Control {
    /// A switch, with its own `On`/`Off` label drawn to its left — the
    /// way Windows 11 Settings labels a toggle.
    Toggle { on: bool },
    /// A track with a thumb and a live value label.
    Slider { value: f32, min: f32, max: f32, unit: &'static str },
    /// A dropdown showing the selected option.
    Choice { options: &'static [&'static str], selected: usize },
    /// A push button.
    Action { label: &'static str },
    /// The row's title is itself the link; the whole row is clickable.
    Link,
    /// A state report: a severity glyph plus the row's two lines.
    Status { severity: Severity },
    /// No control — a row that is only text.
    None,
}

impl Control {
    /// Whether clicking the row does something: what earns a hover glow
    /// and a hand cursor. A slider is dragged, not clicked, so it keeps
    /// the arrow; its thumb still answers the pointer.
    pub fn is_clickable(&self) -> bool {
        matches!(self, Control::Toggle { .. } | Control::Choice { .. } | Control::Action { .. } | Control::Link)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Ok,
    Warning,
    Error,
}

/// One setting. `id` is the page's own stable identifier for it: clicks,
/// value changes and focus all travel by id, never by index, so inserting
/// a row above another cannot silently rewire what a click does.
#[derive(Clone, Debug)]
pub struct Row {
    pub id: u32,
    pub glyph: Option<&'static str>,
    pub title: String,
    pub description: Option<String>,
    pub control: Control,
    pub enabled: bool,
}

impl Row {
    pub fn new(id: u32, title: impl Into<String>) -> Self {
        Self {
            id,
            glyph: None,
            title: title.into(),
            description: None,
            control: Control::None,
            enabled: true,
        }
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn with_glyph(mut self, glyph: &'static str) -> Self {
        self.glyph = Some(glyph);
        self
    }

    pub fn with_control(mut self, control: Control) -> Self {
        self.control = control;
        self
    }

    pub fn disabled(mut self) -> Self {
        self.enabled = false;
        self
    }
}

/// A group of rows drawn on one rounded surface, under an optional
/// caption, optionally headed by a [`Hero`].
#[derive(Clone, Debug)]
pub struct Card {
    pub caption: Option<String>,
    pub hero: Option<Hero>,
    pub rows: Vec<Row>,
}

impl Card {
    pub fn new(rows: Vec<Row>) -> Self {
        Self { caption: None, hero: None, rows }
    }

    pub fn with_caption(caption: impl Into<String>, rows: Vec<Row>) -> Self {
        Self { caption: Some(caption.into()), hero: None, rows }
    }

    /// A card that opens with `hero`, then `rows` below it.
    pub fn with_hero(hero: Hero, rows: Vec<Row>) -> Self {
        Self { caption: None, hero: Some(hero), rows }
    }
}

/// A card's header block: a large picture beside a title and a line or
/// two under it, the way an app's About page introduces itself. Not
/// clickable; it carries no id.
#[derive(Clone, Debug)]
pub struct Hero {
    pub image: Option<HeroImage>,
    pub title: String,
    pub subtitle: String,
    pub detail: Option<String>,
}

/// Premultiplied 32-bit BGRA pixels, `width` x `height`, drawn scaled
/// into the hero's picture square.
#[derive(Clone, Copy, Debug)]
pub struct HeroImage {
    pub pixels: &'static [u8],
    pub width: u32,
    pub height: u32,
}
