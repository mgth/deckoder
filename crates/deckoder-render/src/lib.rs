//! Renders the image of a key from its [`Appearance`].
//!
//! Keys are drawn at `SUPERSAMPLE` times their final size, then scaled down, which is
//! what Automation did (288 px for 96 px keys). The result keeps an alpha channel
//! (transparent outside the rounded corners): the device composes it onto black, an
//! editor onto its own background.

pub mod color;

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use deckoder_model::{Appearance, Color, RenderOptions, TextPosition};
use image::RgbaImage;
use resvg::tiny_skia::{self, Mask, MaskType, PathSegment, Pixmap, PixmapPaint, Point, Transform};
use resvg::usvg;

const SUPERSAMPLE: u32 = 3;
const DEFAULT_ICON_SCALE: f32 = 0.8;
const DEFAULT_TEXT_SIZE: f32 = 0.2;
const PADDING: f32 = 0.06;
const LINE_HEIGHT: f32 = 1.15;
const ICON_EXTENSIONS: [&str; 5] = ["svg", "svgz", "png", "jpg", "jpeg"];
/// SVG icons written by scripts kept parsed; past this, the cache starts over.
const MAX_INLINE_ICONS: usize = 64;
/// Icons of plugins and sites kept loaded; past this, they are read again. A
/// plugin that draws a state in an icon sends a new file each time.
const MAX_UNTRUSTED_ICONS: usize = 256;

/// Whether an icon is SVG markup rather than a name or a path.
pub fn is_inline_svg(icon: &str) -> bool {
    let t = icon.trim_start();
    t.starts_with("<svg") || (t.starts_with("<?xml") && t.contains("<svg"))
}

/// A rendered key and what went wrong while drawing it.
pub struct Rendered {
    pub image: RgbaImage,
    pub warnings: Vec<String>,
    /// Images the key's SVG icon refers to that could not be loaded (a missing
    /// neighbouring PNG…): the icon is drawn without them. Given with every key
    /// that shows the icon, but logged only once, when the icon is loaded, so a
    /// caller that draws frame after frame need not log them again.
    pub resource_warnings: Vec<String>,
}

enum Icon {
    Svg(Box<usvg::Tree>),
    Raster(Pixmap),
}

/// A loaded icon and the images it refers to that could not be loaded.
struct Loaded {
    icon: Icon,
    problems: Vec<String>,
}

pub struct Renderer {
    options: RenderOptions,
    icon_theme: String,
    fonts: Arc<usvg::FontdbResolver>,
    /// Loaded icons by resolved path and whether their SVG may read local files;
    /// `None` for files that failed to load.
    icons: HashMap<(PathBuf, bool), Option<Rc<Loaded>>>,
    untrusted: Untrusted,
    /// Where deckoder stores what it downloads (the icons of web sites).
    downloads: Option<PathBuf>,
    /// Where the daemon stores the icons that application plugins send: no
    /// more chosen by the user than a site's icon.
    plugin_icons: Option<PathBuf>,
    /// SVG icons given as markup, by hash of the markup.
    inline: HashMap<u64, Option<Rc<Loaded>>>,
    /// Colour correction for the deck's screen, when rendering for it.
    lut: Option<color::Lut>,
    cleartype: Option<color::ClearType>,
}

impl Renderer {
    pub fn new(options: RenderOptions) -> Self {
        let icon_theme = if options.icon_theme.is_empty() {
            desktop_icon_theme()
        } else {
            options.icon_theme.clone()
        };
        Self {
            options,
            icon_theme,
            fonts: Arc::new(usvg::FontdbResolver::system()),
            untrusted: Untrusted::default(),
            icons: HashMap::new(),
            downloads: default_downloads_dir(),
            plugin_icons: plugin_icons_dir(),
            inline: HashMap::new(),
            lut: None,
            cleartype: None,
        }
    }

    /// Renders for the deck's screen (with the profile's LUT and ClearType,
    /// relative to `base_dir`), or for a monitor with `None`. Returns what could
    /// not be loaded.
    pub fn set_device_colors(&mut self, base_dir: Option<&Path>) -> Vec<String> {
        self.lut = None;
        self.cleartype = None;
        let Some(dir) = base_dir else {
            return Vec::new();
        };
        let mut errors = Vec::new();
        if !self.options.lut.is_empty() {
            match color::Lut::load(&dir.join(&self.options.lut)) {
                Ok(l) => self.lut = Some(l),
                Err(e) => errors.push(e),
            }
        }
        if let Some(ct) = &self.options.cleartype {
            if ct.kernel.is_empty() {
                self.cleartype = Some(color::ClearType::xl(ct.blur));
            } else {
                match color::ClearType::load(&dir.join(&ct.kernel), ct.blur) {
                    Ok(c) => self.cleartype = Some(c),
                    Err(e) => errors.push(e),
                }
            }
        }
        errors
    }

    /// Whether keys are rendered for the deck's screen.
    pub fn device_colors(&self) -> bool {
        self.lut.is_some() || self.cleartype.is_some()
    }

    pub fn options(&self) -> &RenderOptions {
        &self.options
    }

    /// Sets the directory of downloaded icons (by default the site icons' cache,
    /// `$XDG_CACHE_HOME/deckoder/favicons`). An SVG found there came from the
    /// network and may only use the images embedded in it; one that a profile or
    /// a script names anywhere else was chosen locally and reads the files next
    /// to it, as any SVG viewer does.
    pub fn set_downloads_dir(&mut self, dir: Option<PathBuf>) {
        self.downloads = dir;
        self.icons.clear();
    }

    /// Sets the directory of the icons application plugins send (by default
    /// [`plugin_icons_dir`]). An SVG found there was written by another
    /// program, maybe a sandboxed one: like a downloaded icon, it may only use
    /// the images embedded in it.
    pub fn set_plugin_icons_dir(&mut self, dir: Option<PathBuf>) {
        self.plugin_icons = dir;
        self.icons.clear();
    }

    /// Forgets loaded icons, so that edited files are read again.
    pub fn clear_cache(&mut self) {
        self.icons.clear();
        self.inline.clear();
    }

    /// Draws a key `size` pixels wide. Relative icon paths start at `base_dir`.
    pub fn render(&mut self, a: &Appearance, base_dir: &Path, size: u32) -> Rendered {
        self.render_marked(a, base_dir, size, false)
    }

    /// Like [`Renderer::render`]; `marked` adds the red error mark, e.g. for a key
    /// whose script failed.
    pub fn render_marked(
        &mut self,
        a: &Appearance,
        base_dir: &Path,
        size: u32,
        marked: bool,
    ) -> Rendered {
        let mut warnings = Vec::new();
        let mut resource_warnings = Vec::new();
        let s = (size.max(1) * SUPERSAMPLE) as f32;
        let mut pix = Pixmap::new(s as u32, s as u32).expect("non-zero key size");
        pix.fill(skia_color(a.background.unwrap_or(Color::BLACK)));

        let text = a.text.as_deref().filter(|t| !t.is_empty());
        let position = a.text_position.unwrap_or_default();
        let font_size = a.text_size.unwrap_or(DEFAULT_TEXT_SIZE).clamp(0.02, 1.0) * s;
        let lines = text.map_or(0, |t| t.lines().count().max(1));
        let text_height = lines as f32 * font_size * LINE_HEIGHT;

        if let Some(name) = a.icon.as_deref().filter(|n| !n.is_empty()) {
            // The icon fills the space the label leaves, centred in it.
            let (top, bottom) = match (text.is_some(), position) {
                (true, TextPosition::Bottom) => (0.0, s - text_height - PADDING * s),
                (true, TextPosition::Top) => (text_height + PADDING * s, s),
                _ => (0.0, s),
            };
            let room = (bottom - top).max(1.0);
            let box_size =
                (a.icon_scale.unwrap_or(DEFAULT_ICON_SCALE).clamp(0.0, 1.0) * s).min(room);
            match self.icon(name, base_dir) {
                Ok(loaded) => {
                    draw_icon(&mut pix, &loaded.icon, s / 2.0, top + room / 2.0, box_size);
                    resource_warnings.extend(loaded.problems.iter().cloned());
                }
                Err(e) => {
                    warnings.push(e);
                    draw_error_mark(&mut pix, s);
                }
            }
        }

        if let Some(text) = text {
            let color = a.text_color.unwrap_or(Color::WHITE);
            if let Err(e) = self.draw_text(
                &mut pix,
                text,
                position,
                font_size,
                color,
                a.bold.unwrap_or(false),
            ) {
                warnings.push(e);
            }
        }

        if marked {
            draw_error_mark(&mut pix, s);
        }
        if let Some(lut) = &self.lut {
            lut.apply(pix.data_mut());
        }
        if self.options.corner_radius > 0.0 {
            round_corners(&mut pix, self.options.corner_radius * s);
        }

        let image = match &mut self.cleartype {
            Some(ct) => ct.downscale(pix.data(), s as usize, SUPERSAMPLE as usize),
            None => downscale(pix, size),
        };
        Rendered {
            image,
            warnings,
            resource_warnings,
        }
    }

    fn icon(&mut self, name: &str, base_dir: &Path) -> Result<Rc<Loaded>, String> {
        if is_inline_svg(name) {
            return self.inline_icon(name);
        }
        let (path, trusted) = self
            .resolve_icon(name, base_dir)
            .ok_or_else(|| format!("icône introuvable : « {name} »"))?;
        if !trusted
            && !self.icons.contains_key(&(path.clone(), trusted))
            && self.icons.keys().filter(|(_, t)| !t).count() >= MAX_UNTRUSTED_ICONS
        {
            self.icons.retain(|(_, trusted), _| *trusted);
        }
        let (fonts, untrusted) = (&self.fonts, &mut self.untrusted);
        let entry = self
            .icons
            .entry((path.clone(), trusted))
            .or_insert_with(|| match load_icon(&path, trusted, fonts, untrusted) {
                Ok(loaded) => {
                    // Logged here, once per load, not at each frame drawn.
                    for p in &loaded.problems {
                        tracing::warn!("{p}");
                    }
                    Some(Rc::new(loaded))
                }
                Err(e) => {
                    tracing::warn!("{}: {e}", path.display());
                    None
                }
            });
        entry
            .clone()
            .ok_or_else(|| format!("icône illisible : {}", path.display()))
    }

    /// An icon given as SVG markup, e.g. drawn by a script.
    fn inline_icon(&mut self, svg: &str) -> Result<Rc<Loaded>, String> {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        svg.hash(&mut h);
        let key = h.finish();
        if self.inline.len() >= MAX_INLINE_ICONS && !self.inline.contains_key(&key) {
            self.inline.clear();
        }
        let fonts = &self.fonts;
        let entry = self.inline.entry(key).or_insert_with(|| {
            match svg_tree(svg.as_bytes(), Resources::Inline, fonts) {
                Ok((tree, problems)) => {
                    // Logged here, once per load, not at each frame drawn.
                    for p in &problems {
                        tracing::warn!("icône SVG : {p}");
                    }
                    Some(Rc::new(Loaded {
                        icon: Icon::Svg(Box::new(tree)),
                        problems,
                    }))
                }
                Err(e) => {
                    tracing::warn!("icône SVG : {e}");
                    None
                }
            }
        });
        entry.clone().ok_or_else(|| "icône SVG illisible".into())
    }

    /// A file path if `name` looks like one, otherwise an icon of the theme; and
    /// whether the icon may read the local files it refers to: every file chosen
    /// locally may (the profile's, an icon library's, the theme's), a downloaded
    /// one can only use the images embedded in it.
    fn resolve_icon(&self, name: &str, base_dir: &Path) -> Option<(PathBuf, bool)> {
        let looks_like_path = name.contains('/')
            || Path::new(name)
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| ICON_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()));
        if looks_like_path {
            let path = expand_home(name);
            let path = if path.is_absolute() {
                path
            } else {
                base_dir.join(path)
            };
            if !path.is_file() {
                return None;
            }
            let trusted = !self.is_download(&path);
            return Some((path, trusted));
        }
        freedesktop_icons::lookup(name)
            .with_theme(&self.icon_theme)
            .with_size(256)
            .with_cache()
            .find()
            .map(|p| (p, true))
    }

    /// Whether `path` is in the directory of downloads or of plugin icons,
    /// links and `..` resolved. When either cannot be resolved, it is counted
    /// as downloaded.
    fn is_download(&self, path: &Path) -> bool {
        [&self.downloads, &self.plugin_icons]
            .into_iter()
            .flatten()
            .any(|dir| {
                let dir = match std::fs::canonicalize(dir) {
                    Ok(d) => d,
                    // No directory, no download in it.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
                    Err(_) => return true,
                };
                std::fs::canonicalize(path).map_or(true, |p| p.starts_with(dir))
            })
    }

    fn draw_text(
        &self,
        pix: &mut Pixmap,
        text: &str,
        position: TextPosition,
        font_size: f32,
        color: Color,
        bold: bool,
    ) -> Result<(), String> {
        let s = pix.width() as f32;
        let mut size = font_size;
        // Shrinks the font until the widest line fits.
        for _ in 0..4 {
            let tree = self.text_tree(text, position, size, color, bold, s)?;
            let width = tree.root().bounding_box().map_or(0.0, |b| b.width());
            let max = s * (1.0 - 2.0 * PADDING);
            if width <= max || size < 4.0 {
                resvg::render(&tree, Transform::identity(), &mut pix.as_mut());
                return Ok(());
            }
            size *= max / width * 0.98;
        }
        let tree = self.text_tree(text, position, size, color, bold, s)?;
        resvg::render(&tree, Transform::identity(), &mut pix.as_mut());
        Ok(())
    }

    fn text_tree(
        &self,
        text: &str,
        position: TextPosition,
        font_size: f32,
        color: Color,
        bold: bool,
        s: f32,
    ) -> Result<usvg::Tree, String> {
        let lines: Vec<&str> = text.lines().collect();
        let n = lines.len().max(1) as f32;
        let line = font_size * LINE_HEIGHT;
        // Baseline of the first line; 0.8 em approximates the ascent.
        let first = match position {
            TextPosition::Top => PADDING * s + font_size * 0.8,
            TextPosition::Center => (s - n * line) / 2.0 + font_size * 0.8,
            TextPosition::Bottom => s - PADDING * s - (n - 1.0) * line - font_size * 0.25,
        };
        let families = self
            .options
            .fonts
            .iter()
            .map(|f| {
                if f.contains(' ') {
                    format!("'{f}'")
                } else {
                    f.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        let mut svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="{s}" height="{s}"><text font-family="{}" font-size="{font_size}" font-weight="{}" fill="{}" fill-opacity="{}" text-anchor="middle">"#,
            escape(&families),
            if bold { "bold" } else { "normal" },
            hex(color),
            color.a as f32 / 255.0,
        );
        for (i, l) in lines.iter().enumerate() {
            svg.push_str(&format!(
                r#"<tspan x="{}" y="{}">{}</tspan>"#,
                s / 2.0,
                first + i as f32 * line,
                escape(l)
            ));
        }
        svg.push_str("</text></svg>");
        let resolvers = usvg::Resolvers {
            font: &*self.fonts,
            ..Default::default()
        };
        usvg::Tree::from_str(&svg, &usvg::Options::default(), &resolvers)
            .map_err(|e| format!("texte « {text} » : {e}"))
    }
}

/// Where the images an SVG refers to may come from.
enum Resources<'a> {
    /// Files, relative paths starting at this directory: an icon chosen locally.
    Local(&'a Path),
    /// Only images embedded as `data:` URLs, those that cannot be decoded
    /// reported: markup written by a script or a profile.
    Inline,
    /// Only images embedded as `data:` URLs, those that cannot be decoded
    /// dropped without a word: a site's downloaded icon, which the user did
    /// not write and cannot fix.
    Downloaded,
}

/// Directory of the site icons that deckoder downloads; the same rule as
/// `deckoder_script::favicon::cache_dir`.
fn default_downloads_dir() -> Option<PathBuf> {
    Some(cache_home()?.join("deckoder").join("favicons"))
}

/// Largest side of a raster icon that the user did not choose (a site's, a
/// plugin's): a small file may announce a huge image, slow to decode and heavy
/// to keep.
pub const MAX_UNTRUSTED_SIDE: u32 = 1024;

/// Most images drawn in an SVG that the user did not choose, each `<use>` of
/// one counted: resvg decodes them all at each frame.
const MAX_UNTRUSTED_IMAGES: usize = 16;

/// Most elements in an SVG that the user did not choose, those of the SVG
/// images it embeds and the repetitions of `<use>` counted: a file of 1 KB can
/// ask for a million of them. The largest icon FreeCAD has takes 600.
const MAX_UNTRUSTED_ELEMENTS: usize = 2048;

/// Steps (`feOffset`…) of a filter in an untrusted SVG, real icons having 5 at
/// most: resvg keeps an image of several times the icon for each.
const MAX_FILTER_STEPS: usize = 8;

/// Longest attributes and styles of an element of an untrusted SVG, together,
/// outlines and embedded images aside: usvg may copy a value (a list of dashes,
/// a matrix) to each element.
const MAX_VALUE: usize = 16 << 10;

/// Longest value about fonts (`font-family`): usvg copies it to each letter.
const MAX_FONT: usize = 512;

/// What usvg may keep in memory for a byte of an outline (`d`, `points`) and of
/// a text, whose glyphs become outlines.
const OUTLINE_BYTE: usize = 6;
/// The same where there are arcs, one of 16 bytes being up to 47 curves.
const ARC_BYTE: usize = 150;
const TEXT_BYTE: usize = 32 << 10;

/// An id, as far as the ways to write it are the same everywhere (spaces,
/// quotes and parentheses are not): ids taken for the same only count twice.
fn id_key(id: &str) -> &str {
    id.trim_start()
        .split(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | ')'))
        .next()
        .unwrap_or_default()
}

/// Whether usvg uses this `viewBox`, read as it does.
fn usable_view_box(value: &str) -> bool {
    value.parse::<svgtypes::ViewBox>().is_ok_and(|b| {
        let [x, y, w, h] = [b.x, b.y, b.w, b.h].map(|n| n as f32);
        usvg::NonZeroRect::from_xywh(x, y, w, h).is_some()
    })
}

/// The parts of an SVG that a value refers to: each `url(#id)`, or `url (#id)`
/// as usvg takes it in a filter.
fn references(value: &str) -> impl Iterator<Item = &str> {
    let mut rest = value;
    std::iter::from_fn(move || {
        while let Some(at) = rest.find("url") {
            rest = rest[at + 3..].trim_start();
            let quote = |c: char| c.is_whitespace() || matches!(c, '\'' | '"');
            if let Some(link) = rest.strip_prefix('(')
                && let Some(id) = link.trim_start_matches(quote).strip_prefix('#')
            {
                let key = id_key(id);
                // Not inside the id, which may have `url` in it.
                rest = &id.trim_start()[key.len()..];
                return Some(key);
            }
        }
        None
    })
}

/// How many digits before its decimal point the largest number of `value` may
/// have, two more with a unit: an inch is 96 pixels. The larger an arc, the more
/// curves usvg cuts it into, up to millions; and it may outline strokes at their
/// full size, to know their bounds.
fn whole_digits(value: &str) -> usize {
    let bytes = value.as_bytes();
    let digits = |from: usize| {
        let rest = bytes[from..].iter();
        rest.take_while(|b| b.is_ascii_digit()).count()
    };
    let (mut at, mut most) = (0, 0);
    while at < bytes.len() {
        let start = at;
        // Zeros first: the flags of an arc, stuck to the number after them.
        at += bytes[at..].iter().take_while(|b| **b == b'0').count();
        let whole = digits(at);
        at += whole;
        if bytes.get(at) == Some(&b'.') {
            at += 1 + digits(at + 1);
        }
        let mut power = 0;
        if matches!(bytes.get(at), Some(b'e' | b'E')) {
            at += 1 + usize::from(bytes.get(at + 1) == Some(&b'+'));
            let n = digits(at);
            // Past what a number may hold.
            let past = if n > 0 { 99 } else { 0 };
            power = value[at..at + n].parse::<usize>().unwrap_or(past).min(99);
            at += n;
        }
        if at == start {
            at += 1;
        }
        most = most.max(whole + power);
    }
    let unit = matches!(bytes.trim_ascii_end(), [.., b'n' | b'm' | b't' | b'c']);
    most + if unit { 2 } else { 0 }
}

/// Whether a size is in proportion to another one, and larger than it: such
/// sizes multiply, from one element to those inside it.
fn grows(value: &str) -> bool {
    let value = value.trim();
    match value.strip_suffix('%') {
        Some(n) => !n.trim().parse::<f64>().is_ok_and(|n| n <= 100.0),
        None => value.ends_with("em") || value.ends_with("ex"),
    }
}

/// Whether the entities a document declares may make it much longer: roxmltree
/// replaces as many as there are. One that names others is refused too.
fn has_heavy_entities(svg: &str) -> bool {
    let mut longest = 0;
    for entity in svg.split("<!ENTITY").skip(1) {
        let Some(quote) = entity.find(['"', '\'']) else {
            continue;
        };
        let value = &entity[quote + 1..];
        let end = value.find(&entity[quote..=quote]).unwrap_or(value.len());
        let value = &value[..end];
        if value.split('&').skip(1).any(|v| !v.starts_with('#')) {
            return true;
        }
        longest = longest.max(value.len());
    }
    svg.matches('&').count() * longest > 1 << 20
}

/// An element as style sheets see it, as usvg does.
struct Styled<'a, 'i>(usvg::roxmltree::Node<'a, 'i>);

impl simplecss::Element for Styled<'_, '_> {
    fn parent_element(&self) -> Option<Self> {
        self.0.parent_element().map(Styled)
    }

    fn prev_sibling_element(&self) -> Option<Self> {
        self.0.prev_sibling_element().map(Styled)
    }

    fn has_local_name(&self, name: &str) -> bool {
        self.0.tag_name().name() == name
    }

    fn attribute_matches(&self, name: &str, operator: simplecss::AttributeOperator<'_>) -> bool {
        self.0.attribute(name).is_some_and(|v| operator.matches(v))
    }

    fn pseudo_class_matches(&self, class: simplecss::PseudoClass<'_>) -> bool {
        matches!(class, simplecss::PseudoClass::FirstChild) && self.prev_sibling_element().is_none()
    }
}

/// What usvg makes of an SVG document.
#[derive(Clone, Copy, Default)]
struct Expanded {
    elements: usize,
    /// Memory for its outlines and texts.
    bytes: usize,
    /// Most elements inside one another, itself included.
    height: usize,
    /// Length of its curved outlines of a million units or more.
    large: usize,
}

/// Counts an SVG document once each reference is replaced by what it refers to,
/// as usvg does for a `<use>`, and may do for a mask, a clip path or a filter
/// each time one is used: a file of 3 KB can ask for millions of elements. The
/// error says why it is refused: past [`MAX_UNTRUSTED_ELEMENTS`] or
/// [`MAX_DRAWING_MEMORY`], if some elements repeat themselves, if paths have
/// markers, which usvg repeats at each of their points, if a filter has more than
/// [`MAX_FILTER_STEPS`], or for values whose cost cannot be told. A document that
/// does not parse has no elements: usvg refuses it.
///
/// This follows what usvg 0.51 is known to repeat. Only drawing in another
/// process would hold whatever it does with a document.
fn expanded(svg: &[u8]) -> Result<Expanded, &'static str> {
    use usvg::roxmltree::{Document, Node, NodeId, ParsingOptions};

    /// Elements inside one another, references followed; each takes some stack.
    const MAX_DEPTH: usize = 256;
    const TOO_MANY: &str = "plus de 2048 éléments à dessiner";
    /// What usvg may take for each byte of a [`Expanded::large`] outline whose
    /// stroke has one digit in its width, or two: it outlines strokes at full
    /// size, to know their bounds. Wider, one curve may take 50 MB.
    const STROKES: [usize; 2] = [4 << 10, 160 << 10];
    /// Read again each time they are referred to.
    const DEFINITIONS: [&str; 4] = ["mask", "clipPath", "filter", "pattern"];
    /// Rules of all the style sheets, each tried on each element.
    const MAX_RULES: usize = 4096;

    /// Elements referred to, and how many times each.
    type Targets<'a, 'i> = Vec<(Node<'a, 'i>, usize)>;

    struct Count<'a, 'i> {
        /// The first with each id: what a `<use>` copies.
        first: HashMap<&'a str, Node<'a, 'i>>,
        /// All of them by [`id_key`]: usvg takes the last for the rest.
        by_id: HashMap<&'a str, Vec<Node<'a, 'i>>>,
        sheet: simplecss::StyleSheet<'a>,
        /// Digits of the largest viewport, [`whole_digits`].
        viewport: usize,
        /// Digits of the widest stroke.
        widest: Cell<usize>,
        /// Whether there are strokes.
        stroked: Cell<bool>,
        /// By whether it is only copied, see [`Count::of`]; `None` while an
        /// element is being counted.
        known: HashMap<(NodeId, bool), Option<Expanded>>,
    }

    impl<'a, 'i> Count<'a, 'i> {
        /// [`whole_digits`] of a size, a percentage being of a viewport.
        fn digits(&self, value: &str) -> usize {
            match value.trim_end().strip_suffix('%') {
                // Of 100 % at most, past that see [`grows`].
                Some(n) => (self.viewport + whole_digits(n))
                    .saturating_sub(2)
                    .min(self.viewport),
                None => whole_digits(value),
            }
        }

        /// What `node` refers to or copies, how many times, and how many functions
        /// its filters have: each is a filter.
        fn targets(&self, node: Node<'a, 'i>) -> Result<(Targets<'a, 'i>, usize), &'static str> {
            let tag = node.tag_name().name();
            // Attributes, then what the style sheets and `style` say, whichever
            // wins.
            let mut values: Vec<(&str, &str)> = known_attributes(node).collect();
            for rule in &self.sheet.rules {
                if rule.selector.matches(&Styled(node)) {
                    values.extend(rule.declarations.iter().map(|d| (d.name, d.value)));
                }
            }
            let style = node.attribute("style").unwrap_or_default();
            values.extend(simplecss::DeclarationTokenizer::from(style).map(|d| (d.name, d.value)));
            let mut length = 0;
            let (mut ids, mut links, mut functions) = (HashMap::new(), HashSet::new(), 0);
            for (name, value) in values {
                // `style` is read already; usvg leaves the others: a diagram
                // that draw.io keeps, the steps of an animation.
                let left = matches!(name, "d" | "points" | "href" | "style" | "content" | "src")
                    || name.starts_with("data-")
                    || (name == "values" && !tag.starts_with("fe"));
                if !left {
                    length += name.len() + value.len();
                }
                if length > MAX_VALUE || (name.starts_with("font") && value.len() > MAX_FONT) {
                    return Err("attributs ou styles trop longs");
                }
                if name == "stroke" && value.trim() != "none" {
                    self.stroked.set(true);
                }
                if matches!(name, "font" | "font-size" | "stroke-width") {
                    let digits = match name {
                        // The size only, before that of the lines.
                        "font" => value
                            .split_whitespace()
                            .filter(|v| v.starts_with(|c: char| c.is_ascii_digit() || c == '.'))
                            .filter_map(|v| v.split('/').next())
                            .filter(|v| v.ends_with(|c: char| c.is_ascii_alphabetic()))
                            .map(whole_digits)
                            .max()
                            .unwrap_or(0),
                        "font-size" => whole_digits(value),
                        _ => self.digits(value),
                    };
                    if digits > 5 || (name == "stroke-width" && grows(value)) {
                        return Err("texte ou trait trop grand");
                    }
                    if name == "stroke-width" {
                        self.widest.set(self.widest.get().max(digits));
                    }
                }
                if name.starts_with("marker") && value.contains("url(") {
                    return Err("marqueurs");
                }
                // One element would refer to what another names.
                if matches!(name, "mask" | "clip-path" | "filter") && value.trim() == "inherit" {
                    return Err("masque, découpe ou filtre hérité (inherit)");
                }
                if name == "filter" {
                    functions += value.matches('(').count();
                }
                // Read already, one declaration at a time.
                let linked = if name == "style" { "" } else { value };
                for id in references(linked) {
                    let times = ids.entry(id).or_insert(0);
                    // Only a list of filters applies one again.
                    *times = if name == "filter" {
                        *times + 1
                    } else {
                        (*times).max(1)
                    };
                }
                if name == "href"
                    && let Some(id) = value.trim_start().strip_prefix('#')
                {
                    links.insert(id);
                }
            }
            let named = |id: &str| self.by_id.get(id_key(id)).into_iter().flatten().copied();
            let mut found: Vec<_> = match tag {
                "use" | "tref" => links
                    .iter()
                    .filter_map(|id| self.first.get(id.split(' ').next()?))
                    .map(|n| (*n, 1))
                    .collect(),
                "feImage" | "filter" | "pattern" | "textPath" => {
                    links.into_iter().flat_map(named).map(|n| (n, 1)).collect()
                }
                _ => Vec::new(),
            };
            found.extend(
                ids.into_iter()
                    .flat_map(|(id, times)| named(id).map(move |n| (n, times)))
                    .filter(|(n, _)| DEFINITIONS.contains(&n.tag_name().name())),
            );
            Ok((found, functions))
        }

        /// `copied` for a definition where it is written: usvg copies it, with
        /// each `<use>` inside, but only follows its other references where it is
        /// referred to itself.
        fn of(
            &mut self,
            node: Node<'a, 'i>,
            copied: bool,
            depth: usize,
        ) -> Result<Expanded, &'static str> {
            const TOO_DEEP: &str = "plus de 256 éléments imbriqués";
            if depth > MAX_DEPTH {
                return Err(TOO_DEEP);
            }
            if let Some(known) = self.known.get(&(node.id(), copied)) {
                let known = known.ok_or("élément qui se contient lui-même")?;
                // It may be deeper here than where it was counted.
                return if depth + known.height > MAX_DEPTH + 1 {
                    Err(TOO_DEEP)
                } else {
                    Ok(known)
                };
            }
            self.known.insert((node.id(), copied), None);
            let tag = node.tag_name().name();
            let (targets, functions) = self.targets(node)?;
            let outline = known_attributes(node).map(|(name, value)| match name {
                "d" if value.contains(['a', 'A']) => value.len() * ARC_BYTE,
                "d" | "points" => value.len() * OUTLINE_BYTE,
                _ => 0,
            });
            // All that a `text` contains, or that a `tref` copies: elsewhere,
            // editors keep data of theirs.
            let texts = (tag == "text").then_some(node).into_iter();
            let named = targets.iter().map(|t| t.0).filter(|_| tag == "tref");
            let text = texts
                .chain(named)
                .flat_map(|n| n.descendants())
                .filter(Node::is_text)
                .map(|n| n.text().unwrap_or_default().len());
            // Straight lines cost nothing more.
            let curved = |c: char| "aAcCqQsStT".contains(c);
            let large = known_attributes(node)
                .filter(|(name, value)| match *name {
                    "d" => value.contains(curved) && whole_digits(value) > 6,
                    "r" | "rx" | "ry" => self.digits(value) > 6,
                    _ => false,
                })
                .map(|(name, value)| match name {
                    "d" if value.contains(['a', 'A']) => value.len() * ARC_BYTE / OUTLINE_BYTE,
                    _ => value.len(),
                })
                .sum();
            let mut total = Expanded {
                elements: 1 + functions,
                height: 1,
                bytes: outline.sum::<usize>() + text.sum::<usize>() * TEXT_BYTE,
                large,
            };
            let children = node.children().filter(Node::is_element).map(|n| {
                let definition = DEFINITIONS.contains(&n.tag_name().name());
                (n, copied || definition, 1)
            });
            let followed = !copied || matches!(tag, "use" | "tref");
            let targets = targets.into_iter().filter(|_| followed);
            let (patterns, targets): (Vec<_>, Vec<_>) = targets
                .map(|(n, times)| (n, copied, times))
                .partition(|(n, ..)| n.tag_name().name() == "pattern");
            let mut shapes = total.elements + total.bytes / TEXT_BYTE;
            for (n, copied, times) in children.chain(targets).chain(patterns) {
                let more = self.of(n, copied, depth + 1)?;
                // All that is inside may inherit a pattern, which usvg copies to
                // each shape and piece of text.
                let pattern = n.tag_name().name() == "pattern" && !copied;
                let copies = if pattern { shapes } else { times };
                let add = |a: usize, b: usize| a.saturating_add(b.saturating_mul(copies));
                total = Expanded {
                    elements: add(total.elements, more.elements),
                    bytes: add(total.bytes, more.bytes),
                    height: total.height.max(more.height + 1),
                    large: add(total.large, more.large),
                };
                if !pattern {
                    shapes = total.elements + total.bytes / TEXT_BYTE;
                }
                if total.elements > MAX_UNTRUSTED_ELEMENTS {
                    return Err(TOO_MANY);
                }
            }
            if total.bytes as u64 > MAX_DRAWING_MEMORY {
                return Err("trop de mémoire pour ses tracés et ses textes");
            }
            self.known.insert((node.id(), copied), Some(total));
            Ok(total)
        }
    }

    /// The attributes usvg may read: editors add others.
    fn known_attributes<'a>(node: Node<'a, '_>) -> impl Iterator<Item = (&'a str, &'a str)> {
        node.attributes()
            .filter(|a| {
                a.namespace().is_none_or(|uri| {
                    matches!(
                        uri,
                        "http://www.w3.org/2000/svg"
                            | "http://www.w3.org/1999/xlink"
                            | "http://www.w3.org/XML/1998/namespace"
                    )
                })
            })
            .map(|a| (a.name(), a.value()))
    }

    let Ok(text) = std::str::from_utf8(svg) else {
        return Ok(Expanded::default());
    };
    if has_heavy_entities(text) {
        return Err("entités XML");
    }
    let options = ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let Ok(doc) = Document::parse_with_options(text, options) else {
        return Ok(Expanded::default());
    };
    let (mut first, mut by_id) = (HashMap::new(), HashMap::<_, Vec<_>>::new());
    let mut sheets = Vec::new();
    // Without any size, that of usvg is 100.
    let mut largest = 3;
    // The size of the icon itself is not used if it has a `viewBox`, unless
    // usvg cannot use that one.
    let mut boxes = known_attributes(doc.root_element())
        .filter(|(name, _)| *name == "viewBox")
        .map(|(_, value)| usable_view_box(value))
        .peekable();
    let boxed = boxes.peek().is_some() && boxes.all(|usable| usable);
    for (i, node) in doc.descendants().filter(Node::is_element).enumerate() {
        if i >= MAX_UNTRUSTED_ELEMENTS {
            return Err(TOO_MANY);
        }
        let tag = node.tag_name().name();
        if let Some(id) = node.attribute("id") {
            first.entry(id).or_insert(node);
        }
        for (name, value) in known_attributes(node) {
            let radius =
                matches!(name, "r" | "rx" | "ry") && matches!(tag, "circle" | "ellipse" | "rect");
            // What radii in percents are relative to; that of the icon itself
            // multiplies nothing.
            let sized =
                matches!(name, "width" | "height") && matches!(tag, "svg" | "symbol" | "use");
            let root = node == doc.root_element();
            let viewport = sized && !root;
            if name == "viewBox" || (sized && !(root && boxed)) {
                // A font has up to six digits, in `ex`; percentages are of 100
                // at the root, and [`grows`] keeps the others within what they
                // are of. usvg leaves what follows the numbers of a `viewBox`.
                let font = value.trim_end().ends_with("em") || value.trim_end().ends_with("ex");
                let digits = match sized && !root && value.contains('%') {
                    true => 0,
                    false => whole_digits(value) + if font { 6 } else { 0 },
                };
                largest = largest.max(digits);
            }
            let size = matches!(name, "d" | "points" | "width" | "height" | "viewBox");
            if ((radius || viewport) && grows(value))
                || ((radius || size) && whole_digits(value) > 9)
            {
                return Err("taille relative ou nombre trop grand");
            }
            if name == "id" {
                by_id.entry(id_key(value)).or_default().push(node);
            }
        }
        if tag == "style" {
            let texts = node.children().filter(Node::is_text);
            sheets.push(texts.filter_map(|n| n.text()).collect::<String>());
        }
        let steps = node.children().filter(Node::is_element).count();
        if tag == "filter" && steps > MAX_FILTER_STEPS {
            return Err("filtre de plus de 8 étapes");
        }
    }
    // Each selector of a rule gets a copy of its declarations.
    let all = |c: char| sheets.iter().map(|s| s.matches(c).count()).sum::<usize>();
    let copies = all(',') * all(':');
    // Each apart, as usvg does: one may end in the middle of a rule.
    let mut sheet = simplecss::StyleSheet::new();
    if copies <= 1 << 20 {
        sheets.iter().for_each(|s| sheet.parse_more(s));
    }
    // Each part of a selector is tried on all the elements around.
    let nested = |r: &simplecss::Rule| {
        let selector = r.selector.to_string();
        let parts = selector.split_whitespace();
        parts.filter(|p| !matches!(*p, ">" | "+")).count() > 3
    };
    if copies > 1 << 20 || sheet.rules.len() > MAX_RULES || sheet.rules.iter().any(nested) {
        return Err("feuille de style trop complexe");
    }
    let mut count = Count {
        first,
        viewport: largest,
        widest: Cell::new(1),
        stroked: Cell::new(false),
        by_id,
        sheet,
        known: HashMap::new(),
    };
    let total = count.of(doc.root_element(), false, 0)?;
    let strokes = match count.widest.get() {
        _ if !count.stroked.get() => 0,
        0 | 1 => total.large.saturating_mul(STROKES[0]),
        2 => total.large.saturating_mul(STROKES[1]),
        _ if total.large > 0 => usize::MAX,
        _ => 0,
    };
    if strokes as u64 > MAX_DRAWING_MEMORY {
        return Err("trop de mémoire pour ses traits");
    }
    Ok(total)
}

/// Whether `data` is a gzip stream (an SVGZ), which usvg decompresses whole,
/// whatever its size.
fn is_gzip(data: &[u8]) -> bool {
    data.starts_with(&[0x1f, 0x8b])
}

/// Width and height a raster image announces in its header, without decoding
/// it; `None` if the header does not read.
pub fn raster_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let by_image = image::ImageReader::new(std::io::Cursor::new(data))
        .with_guessed_format()
        .ok()
        .and_then(|r| r.into_dimensions().ok());
    by_image.or_else(|| {
        image_webp::WebPDecoder::new(std::io::Cursor::new(data))
            .ok()
            .map(|d| d.dimensions())
    })
}

/// Decodes an image the user did not choose, within [`MAX_UNTRUSTED_SIDE`].
fn decode_untrusted(data: &[u8]) -> image::ImageResult<image::DynamicImage> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(data)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_UNTRUSTED_SIDE);
    limits.max_image_height = Some(MAX_UNTRUSTED_SIDE);
    limits.max_alloc = Some(64 << 20);
    reader.limits(limits);
    reader.decode()
}

/// Directory where the daemon stores the icons that application plugins send:
/// `$XDG_CACHE_HOME/deckoder/apps`.
pub fn plugin_icons_dir() -> Option<PathBuf> {
    Some(cache_home()?.join("deckoder").join("apps"))
}

fn cache_home() -> Option<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
}

/// Parses an SVG; its text uses the system fonts, its images come from
/// `resources`. Also returns the images of a local SVG or of SVG markup that
/// could not be loaded or decoded (usvg and resvg skip them and only log it);
/// markup and a downloaded SVG are refused local files on purpose, which is
/// no problem to report, and a downloaded SVG's own broken images are none
/// either.
fn svg_tree(
    data: &[u8],
    resources: Resources,
    fonts: &usvg::FontdbResolver,
) -> Result<(usvg::Tree, Vec<String>), String> {
    let untrusted = matches!(resources, Resources::Downloaded);
    // What an SVG the user did not choose may still draw.
    let (images, elements, bytes) = (
        AtomicUsize::new(MAX_UNTRUSTED_IMAGES),
        AtomicUsize::new(MAX_UNTRUSTED_ELEMENTS),
        AtomicUsize::new(MAX_DRAWING_MEMORY as usize),
    );
    let spend = |left: &AtomicUsize, n: usize| {
        left.try_update(Ordering::Relaxed, Ordering::Relaxed, |l| l.checked_sub(n))
            .is_ok()
    };
    let spend_document = |svg: &[u8]| {
        let e = expanded(svg)?;
        if !(spend(&elements, e.elements) && spend(&bytes, e.bytes)) {
            return Err("trop d'éléments à dessiner");
        }
        Ok(())
    };
    if untrusted {
        if is_gzip(data) {
            return Err("SVG compressé refusé".into());
        }
        spend_document(data).map_err(|why| format!("SVG refusé : {why}"))?;
    }
    let opt = usvg::Options {
        resources_dir: match resources {
            Resources::Local(dir) => Some(dir.to_path_buf()),
            Resources::Inline | Resources::Downloaded => None,
        },
        ..Default::default()
    };
    let failures = Mutex::new(Vec::new());
    let mut resolvers = usvg::Resolvers {
        font: fonts,
        ..Default::default()
    };
    let (by_name, by_data) = (
        usvg::ImageHrefResolver::default_string_resolver(),
        usvg::ImageHrefResolver::default_data_resolver(),
    );
    let report = !untrusted;
    if report {
        failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(undecodable_data_urls(data));
    }
    let found = &failures;
    // Copied into both resolvers.
    let failed = move |problem: String| {
        if report {
            found
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(problem);
        }
    };
    // usvg reads only the header of a raster image; one whose pixels cannot
    // be decoded is dropped here, as resvg would skip it (with a log line at
    // each frame).
    resolvers.image_href.resolve_data = Box::new(move |mime, data, opt, r| {
        // In an SVG the user did not choose, an embedded raster image is held
        // to the same size as a raster icon: resvg would decode it whole at
        // each frame.
        // An image whose size cannot be read (another format) is dropped too,
        // unless it is an SVG, drawn at the size asked, and not compressed.
        let too_big = |(w, h): (u32, u32)| w > MAX_UNTRUSTED_SIDE || h > MAX_UNTRUSTED_SIDE;
        let accepted = || match raster_dimensions(&data) {
            Some(size) => !too_big(size),
            None => {
                !is_gzip(&data)
                    && data.windows(4).any(|w| w == b"<svg")
                    && spend_document(&data).is_ok()
            }
        };
        // usvg asks for an image again at each `<use>` of it.
        if untrusted && !(spend(&images, 1) && accepted()) {
            return None;
        }
        let unknown = untrusted && raster_dimensions(&data).is_none();
        let image = by_data(mime, data.clone(), opt, r)
            // Another raster format, whatever text it hides: not decoded.
            .filter(|i| !unknown || matches!(i, usvg::ImageKind::SVG(_)))
            .filter(decodes);
        match &image {
            None => failed(format!("image intégrée ({mime}) illisible")),
            // Its own embedded images that usvg drops unread.
            Some(usvg::ImageKind::SVG(_)) if report => {
                undecodable_data_urls(&data).into_iter().for_each(&failed)
            }
            Some(_) => {}
        }
        image
    });
    resolvers.image_href.resolve_string = match resources {
        // The default resolver reads any path the SVG names.
        Resources::Inline | Resources::Downloaded => Box::new(|_, _, _| None),
        Resources::Local(_) => Box::new(move |href, opt, r| {
            let image = by_name(href, opt, r).filter(decodes);
            match &image {
                // A `data:` URL that does not parse comes here; it was
                // reported by `undecodable_data_urls`.
                None if looks_like_data_url(href) => {}
                None => failed(format!("image « {href} » introuvable ou illisible")),
                Some(usvg::ImageKind::SVG(_)) => {
                    if let Ok(data) = std::fs::read(opt.get_abs_path(Path::new(href))) {
                        undecodable_data_urls(&data).into_iter().for_each(&failed)
                    }
                }
                Some(_) => {}
            }
            image
        }),
    };
    let tree = usvg::Tree::from_data(data, &opt, &resolvers).map_err(|e| e.to_string())?;
    drop(resolvers);
    Ok((
        tree,
        failures.into_inner().unwrap_or_else(|e| e.into_inner()),
    ))
}

/// The embedded images of an SVG document (not of the SVG images it embeds)
/// whose `data:` URL does not decode: usvg drops them, with a log line,
/// before any resolver sees them. They are found as usvg finds them: the
/// `href` of `image` and `feImage` elements, decoded by the same decoder.
fn undecodable_data_urls(svg: &[u8]) -> Vec<String> {
    let unzipped;
    let svg = if is_gzip(svg) {
        match usvg::decompress_svgz(svg) {
            Ok(d) => {
                unzipped = d;
                &unzipped[..]
            }
            // usvg refuses the whole icon: reported as such.
            Err(_) => return Vec::new(),
        }
    } else {
        svg
    };
    let Ok(text) = std::str::from_utf8(svg) else {
        return Vec::new();
    };
    let options = usvg::roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let Ok(doc) = usvg::roxmltree::Document::parse_with_options(text, options) else {
        return Vec::new();
    };
    const SVG_NS: &str = "http://www.w3.org/2000/svg";
    const XLINK_NS: &str = "http://www.w3.org/1999/xlink";
    let mut problems = Vec::new();
    // usvg takes elements without a namespace for SVG ones too.
    for node in doc.descendants().filter(|n| {
        matches!(n.tag_name().namespace(), None | Some(SVG_NS))
            && matches!(n.tag_name().name(), "image" | "feImage")
    }) {
        // As usvg: `href` before `xlink:href`.
        let attr = |ns| {
            node.attributes()
                .find(|a| a.name() == "href" && a.namespace() == ns)
                .map(|a| a.value())
        };
        let Some(href) = attr(None).or_else(|| attr(Some(XLINK_NS))) else {
            continue;
        };
        if !looks_like_data_url(href) {
            continue;
        }
        match data_url::DataUrl::process(href) {
            Ok(url) => {
                if url.decode_to_vec().is_err() {
                    let mime = url.mime_type();
                    problems.push(format!(
                        "image intégrée ({}/{}) illisible : texte Base64 invalide",
                        mime.type_, mime.subtype
                    ));
                }
            }
            Err(_) => problems.push("image intégrée illisible : adresse data: invalide".into()),
        }
    }
    problems
}

/// Whether `href` is meant as a `data:` URL (as the URL parser reads the
/// scheme: surrounding spaces ignored, any case).
fn looks_like_data_url(href: &str) -> bool {
    href.trim_matches(|c: char| c.is_ascii_whitespace() || c.is_ascii_control())
        .get(..5)
        .is_some_and(|s| s.eq_ignore_ascii_case("data:"))
}

/// Whether resvg can draw `image`: usvg's resolvers accept a raster image
/// on its header alone, resvg decodes its pixels when drawing and skips it,
/// with a log line at each frame, if they are broken (a truncated file). Each
/// format is decoded here by the decoder resvg uses for it, with its options.
fn decodes(image: &usvg::ImageKind) -> bool {
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;
    match image {
        usvg::ImageKind::SVG(_) => true,
        usvg::ImageKind::PNG(data) => Pixmap::decode_png(data).is_ok(),
        usvg::ImageKind::JPEG(data) => {
            let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGBA);
            let mut d =
                zune_jpeg::JpegDecoder::new_with_options(std::io::Cursor::new(&data[..]), options);
            d.decode_headers().is_ok()
                && d.output_colorspace() == Some(ColorSpace::RGBA)
                && d.decode().is_ok()
        }
        usvg::ImageKind::GIF(data) => {
            let mut options = gif::DecodeOptions::new();
            options.set_color_output(gif::ColorOutput::RGBA);
            options
                .read_info(&data[..])
                .is_ok_and(|mut d| matches!(d.read_next_frame(), Ok(Some(_))))
        }
        usvg::ImageKind::WEBP(data) => {
            image_webp::WebPDecoder::new(std::io::Cursor::new(&data[..])).is_ok_and(|mut d| {
                d.output_buffer_size()
                    .is_some_and(|n| d.read_image(&mut vec![0; n]).is_ok())
            })
        }
    }
}

/// Side of the image kept of an SVG that the user did not choose: about what a
/// key draws it at, supersampled.
const UNTRUSTED_SVG_SIDE: f32 = 320.0;
/// Time such an SVG has to be drawn; a real icon takes a few milliseconds.
const UNTRUSTED_SVG_TIME: Duration = Duration::from_secs(1);
/// Drawings past their time that may still run before others are refused.
const MAX_OVERDUE: usize = 4;

/// Draws the SVGs that the user did not choose, once each and in another
/// thread: masks, filters or long texts make a small file take
/// minutes, during which the daemon would answer nothing.
#[derive(Default)]
struct Untrusted {
    /// Hashes of the SVGs that ran out of time: not tried again, even when the
    /// icons are read again.
    refused: HashSet<u64>,
    /// Threads that draw; one past its time cannot be stopped.
    running: Arc<AtomicUsize>,
}

impl Untrusted {
    fn draw(&mut self, svg: Vec<u8>, fonts: &Arc<usvg::FontdbResolver>) -> Result<Pixmap, String> {
        self.draw_by(svg, fonts, rasterize)
    }

    fn draw_by(
        &mut self,
        svg: Vec<u8>,
        fonts: &Arc<usvg::FontdbResolver>,
        rasterize: impl FnOnce(&[u8], &usvg::FontdbResolver) -> Result<Pixmap, String> + Send + 'static,
    ) -> Result<Pixmap, String> {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        svg.hash(&mut h);
        let key = h.finish();
        let too_slow = || Err("SVG refusé : trop long à dessiner".to_string());
        if self.refused.contains(&key) {
            return too_slow();
        }
        if self.running.load(Ordering::Relaxed) >= MAX_OVERDUE {
            return Err("SVG refusé : d'autres sont encore en cours de dessin".into());
        }
        if svg.windows(5).any(|w| w == b"<text") {
            // The system fonts, loaded at the first text, do not count.
            let text = br#"<svg xmlns="http://www.w3.org/2000/svg"><text>a</text></svg>"#;
            let _ = svg_tree(text, Resources::Inline, fonts);
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let (fonts, running) = (fonts.clone(), self.running.clone());
        running.fetch_add(1, Ordering::Relaxed);
        let thread = std::thread::Builder::new()
            .name("deckoder-svg".into())
            // Nested elements recurse: as much as a main thread has.
            .stack_size(8 << 20)
            .spawn(move || {
                let drawn = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    rasterize(&svg, &fonts)
                }));
                running.fetch_sub(1, Ordering::Relaxed);
                let _ = tx.send(drawn.unwrap_or_else(|_| Err("SVG illisible".into())));
            });
        if let Err(e) = thread {
            self.running.fetch_sub(1, Ordering::Relaxed);
            return Err(e.to_string());
        }
        rx.recv_timeout(UNTRUSTED_SVG_TIME).unwrap_or_else(|_| {
            self.refused.insert(key);
            too_slow()
        })
    }
}

/// Most memory the images that resvg needs to draw an untrusted SVG may take:
/// a failed allocation would abort the daemon. Up to [`MAX_OVERDUE`] drawings may
/// run at once, those past their time included.
const MAX_DRAWING_MEMORY: u64 = 256 << 20;

/// What stroking and filling take for each point of an outline, and for each dash
/// of a stroke, which gets its own outline.
const STROKED_POINT: u64 = 4 << 10;
const FILLED_POINT: u64 = 256;
const DASH: u64 = 4 << 10;

/// Largest stroked outline in pixels: past it, tiny-skia may cut one curve into
/// more points than those counted, or panic twice, which aborts the process.
const MAX_STROKE_SIZE: f32 = 3e4;

/// The same for any outline, past which tiny-skia may panic.
const MAX_FILL_SIZE: f32 = 1e8;

/// The most bytes resvg holds at once to draw an SVG, once parsed, counted
/// without drawing it: each layer, mask, clip path and filter needs images as large as the
/// layer it applies to, kept while what is inside it, or next in its chain, is
/// drawn. The functions follow those of resvg (`render.rs`, `mask.rs`,
/// `clip.rs`, `filter.rs`, `image.rs`) and stop past [`MAX_DRAWING_MEMORY`];
/// `the_memory_of_a_drawing_is_not_underestimated` compares them to it.
#[derive(Default)]
struct Memory {
    peak: u64,
}

/// Where resvg draws at some point.
#[derive(Clone, Copy)]
struct Canvas {
    /// From the current node to the pixels.
    transform: Transform,
    size: Size,
    /// Bounds of the layer of a filtered group, larger than the canvas.
    filter_bounds: Size,
    /// Bytes held meanwhile, this canvas included.
    held: u64,
}

/// Width and height in pixels.
#[derive(Clone, Copy)]
struct Size(f32, f32);

impl Size {
    fn pixels(self) -> u64 {
        let side = |l: f32| {
            if l.is_nan() {
                u64::MAX
            } else {
                l.ceil() as u64
            }
        };
        side(self.0).saturating_mul(side(self.1))
    }

    /// An RGBA image.
    fn bytes(self) -> u64 {
        self.pixels().saturating_mul(4)
    }

    /// Bounds of this rectangle once transformed, rounded out as resvg does.
    fn through(self, t: Transform) -> Size {
        let Size(w, h) = self;
        Size(
            w * t.sx.abs() + h * t.kx.abs() + 2.0,
            w * t.ky.abs() + h * t.sy.abs() + 2.0,
        )
    }

    fn at_most(self, max: Size) -> Size {
        Size(self.0.min(max.0), self.1.min(max.1))
    }
}

/// Why an SVG is refused.
type Refusal = Result<(), &'static str>;

impl Canvas {
    /// The same, for what has a transform of its own.
    fn within(self, transform: Transform) -> Self {
        Self {
            transform: self.transform.pre_concat(transform),
            ..self
        }
    }
}

impl Memory {
    /// The images needed to draw `tree` on `w`×`h` pixels, themselves counted.
    fn tree(&mut self, tree: &usvg::Tree, transform: Transform, w: u32, h: u32) -> Refusal {
        let size = Size(w as f32, h as f32);
        let canvas = Canvas {
            transform,
            size,
            filter_bounds: size,
            held: 0,
        };
        let canvas = self.hold(canvas, size.bytes())?;
        self.document(tree, canvas)
    }

    /// `resvg::render`.
    fn document(&mut self, tree: &usvg::Tree, canvas: Canvas) -> Refusal {
        let Size(w, h) = canvas.size;
        self.nodes(
            tree.root(),
            Canvas {
                filter_bounds: Size(5.0 * w, 5.0 * h),
                ..canvas
            },
        )
    }

    /// `bytes` more are allocated, and kept as long as `canvas` is used.
    fn hold(&mut self, mut canvas: Canvas, bytes: u64) -> Result<Canvas, &'static str> {
        canvas.held = canvas.held.saturating_add(bytes);
        self.peak = self.peak.max(canvas.held);
        if canvas.held > MAX_DRAWING_MEMORY {
            return Err("trop de mémoire pour le dessiner");
        }
        Ok(canvas)
    }

    fn nodes(&mut self, parent: &usvg::Group, canvas: Canvas) -> Refusal {
        parent.children().iter().try_for_each(|node| match node {
            usvg::Node::Group(g) => self.group(g, canvas),
            usvg::Node::Path(p) => self.path(p, canvas),
            usvg::Node::Image(i) => self.image(i, canvas),
            usvg::Node::Text(t) => self.group(t.flattened(), canvas),
        })
    }

    fn path(&mut self, path: &usvg::Path, canvas: Canvas) -> Refusal {
        let paints = [
            path.fill().map(|f| f.paint()),
            path.stroke().map(|s| s.paint()),
        ];
        // resvg draws its tile whole, whatever its size.
        let is_pattern = |p: &Option<&usvg::Paint>| matches!(p, Some(usvg::Paint::Pattern(_)));
        if paints.iter().any(is_pattern) {
            return Err("motif de remplissage (pattern)");
        }
        let (t, bounds) = (canvas.transform, path.data().bounds());
        let scale = t.sx.hypot(t.ky).max(t.kx.hypot(t.sy));
        let side = bounds.width().max(bounds.height());
        // Nor what is not a number.
        let fits = scale * side <= MAX_FILL_SIZE;
        if !fits {
            return Err("tracé trop grand");
        }
        let points = path.data().points();
        let mut bytes = points.len() as u64 * FILLED_POINT;
        if let Some(stroke) = path.stroke() {
            // How far joins may go: tiny-skia blunts the sharpest of the others.
            let reach = match stroke.linejoin() {
                usvg::LineJoin::MiterClip => stroke.miterlimit().get().max(1.0),
                usvg::LineJoin::Miter => stroke.miterlimit().get().clamp(1.0, 90.0),
                _ => 1.0,
            };
            let side = side + stroke.width().get() * reach;
            let fits = scale * side <= MAX_STROKE_SIZE;
            if !fits {
                return Err("trait trop grand");
            }
            bytes += points.len() as u64 * STROKED_POINT;
            if let Some(dashes) = stroke.dasharray() {
                // A curve is no longer than between its control points; nothing
                // is drawn from an outline to the next.
                let (mut length, mut outlines) = (0.0, 0.0);
                let (mut start, mut last) = (Point::zero(), Point::zero());
                for segment in path.data().segments() {
                    let through: &[Point] = match &segment {
                        PathSegment::MoveTo(p) => {
                            outlines += 1.0;
                            (start, last) = (*p, *p);
                            continue;
                        }
                        PathSegment::LineTo(p) => &[*p],
                        PathSegment::QuadTo(a, p) => &[*a, *p],
                        PathSegment::CubicTo(a, b, p) => &[*a, *b, *p],
                        PathSegment::Close => &[start],
                    };
                    for p in through {
                        length += last.distance(*p);
                        last = *p;
                    }
                }
                // One length in two is drawn.
                let drawn = dashes.len() as f32 / 2.0;
                // The list starts again with each outline, and may not end.
                let lists = outlines + length / dashes.iter().sum::<f32>();
                let count = outlines + lists * drawn;
                // tiny-skia draws no more dashes.
                bytes += (count.min(1e6) as u64).saturating_mul(DASH);
            }
        }
        self.hold(canvas, bytes).map(|_| ())
    }

    fn image(&mut self, image: &usvg::Image, canvas: Canvas) -> Refusal {
        match image.kind() {
            usvg::ImageKind::SVG(tree) => {
                let canvas = self.hold(canvas, canvas.size.bytes())?;
                self.document(tree, canvas)
            }
            // Decoded, then converted: `MAX_UNTRUSTED_SIDE` at most.
            _ => self
                .hold(canvas, 3 * 4 * u64::from(MAX_UNTRUSTED_SIDE).pow(2))
                .map(|_| ()),
        }
    }

    fn group(&mut self, group: &usvg::Group, canvas: Canvas) -> Refusal {
        let mut canvas = canvas.within(group.transform());
        if !group.should_isolate() {
            return self.nodes(group, canvas);
        }
        let Some(bbox) = group.layer_bounding_box() else {
            return Ok(()); // not drawn
        };
        let filtered = !group.filters().is_empty();
        if filtered {
            // A filter applies in the group's own axes, scaled, and the bounds
            // are converted to these axes: they grow without limit as a skew
            // brings the axes together.
            let t = canvas.transform;
            let (sx, sy) = (t.sx.hypot(t.ky), t.kx.hypot(t.sy));
            let axes = Transform::from_row(t.sx / sx, t.ky / sx, t.kx / sy, t.sy / sy, 0.0, 0.0);
            let Some(inverse) = axes.invert() else {
                return Ok(()); // not drawn
            };
            canvas.transform = inverse.pre_concat(t);
            canvas.filter_bounds = canvas.filter_bounds.through(inverse);
        }
        let bounds = if filtered {
            canvas.filter_bounds
        } else {
            canvas.size
        };
        let bbox = Size(bbox.width(), bbox.height()).through(canvas.transform);
        canvas.size = Size(bbox.0 + 4.0, bbox.1 + 4.0).at_most(bounds);
        canvas = self.hold(canvas, canvas.size.bytes())?;
        self.nodes(group, canvas)?;
        for filter in group.filters() {
            self.filter(filter, canvas)?;
        }
        if let Some(clip) = group.clip_path() {
            self.clip(clip, canvas)?;
        }
        if let Some(mask) = group.mask() {
            self.mask(mask, canvas)?;
        }
        Ok(())
    }

    /// A mask and those applied to it: an image and its alpha channel each,
    /// kept to the end of the chain.
    fn mask(&mut self, mask: &usvg::Mask, mut canvas: Canvas) -> Refusal {
        let mut next = Some(mask);
        while let Some(mask) = next {
            canvas = self.hold(canvas, canvas.size.pixels().saturating_mul(5))?;
            self.nodes(mask.root(), canvas)?;
            next = mask.mask();
        }
        Ok(())
    }

    /// As [`Self::mask`].
    fn clip(&mut self, clip: &usvg::ClipPath, mut canvas: Canvas) -> Refusal {
        let mut next = Some(clip);
        while let Some(clip) = next {
            canvas = self.hold(canvas, canvas.size.pixels().saturating_mul(5))?;
            // Not that of the next one.
            self.clip_nodes(clip.root(), canvas.within(clip.transform()))?;
            next = clip.clip_path();
        }
        Ok(())
    }

    /// Only the shapes of a clip path count, and their own clip paths.
    fn clip_nodes(&mut self, parent: &usvg::Group, canvas: Canvas) -> Refusal {
        parent.children().iter().try_for_each(|node| match node {
            usvg::Node::Group(g) => {
                let canvas = canvas.within(g.transform());
                match g.clip_path() {
                    Some(clip) => {
                        let canvas = self.hold(canvas, canvas.size.bytes())?;
                        self.clip_nodes(g, canvas)?;
                        self.clip(clip, canvas)
                    }
                    None => self.clip_nodes(g, canvas),
                }
            }
            usvg::Node::Path(p) => self.path(p, canvas),
            usvg::Node::Image(_) => Ok(()),
            usvg::Node::Text(t) => self.clip_nodes(t.flattened(), canvas),
        })
    }

    /// The results of the steps of a filter, as if all were kept to its end.
    fn filter(&mut self, filter: &usvg::filter::Filter, mut canvas: Canvas) -> Refusal {
        use usvg::filtra_types::Primitive;
        // The source, its alpha channel and both in linear colors, then what a
        // blur or a morphology works on.
        let mut images = 3 + 2;
        let mut matrices = 0;
        for node in filter.nodes() {
            // The result, and the same in the other color space.
            images += 2;
            match &node.primitive {
                Primitive::DropShadow(_) => images += 3,
                // One row of floats, channel by channel, for each of the matrix.
                Primitive::ConvolveMatrix(m) => {
                    let row = (canvas.size.0 as u64 + 16).saturating_add(m.order_x.into());
                    matrices = row.saturating_mul(16 * u64::from(m.order_y)).max(matrices);
                }
                _ => {}
            }
        }
        // A blur pads its images.
        let image = Size(canvas.size.0 + 64.0, canvas.size.1 + 64.0);
        canvas = self.hold(canvas, image.bytes().saturating_mul(images))?;
        canvas = self.hold(canvas, matrices)?;
        // `feImage` draws in one of these images, on its own.
        let (sx, sy) = canvas.transform.get_scale();
        let canvas = Canvas {
            transform: Transform::from_scale(sx, sy),
            filter_bounds: canvas.size,
            ..canvas
        };
        filter.nodes().iter().try_for_each(|n| match &n.primitive {
            Primitive::Image(root) => self.nodes(root, canvas),
            _ => Ok(()),
        })
    }
}

/// Scale, width and height at which an untrusted SVG is drawn.
fn untrusted_size(tree: &usvg::Tree) -> (Transform, u32, u32) {
    let (w, h) = (tree.size().width(), tree.size().height());
    let k = UNTRUSTED_SVG_SIDE / w.max(h);
    let side = |l: f32| (l * k).round().max(1.0) as u32;
    (Transform::from_scale(k, k), side(w), side(h))
}

/// An SVG that the user did not choose, drawn at [`UNTRUSTED_SVG_SIDE`].
fn rasterize(svg: &[u8], fonts: &usvg::FontdbResolver) -> Result<Pixmap, String> {
    let (tree, _) = svg_tree(svg, Resources::Downloaded, fonts)?;
    let (scale, w, h) = untrusted_size(&tree);
    Memory::default()
        .tree(&tree, scale, w, h)
        .map_err(|why| format!("SVG refusé : {why}"))?;
    let mut pix = Pixmap::new(w, h).ok_or("image vide")?;
    resvg::render(&tree, scale, &mut pix.as_mut());
    Ok(pix)
}

/// Loads an SVG or raster icon; SVG text uses the system fonts. An SVG reads
/// the local images it refers to only if `trusted`; those it could not load
/// are named in the problems, after the icon's path.
fn load_icon(
    path: &Path,
    trusted: bool,
    fonts: &Arc<usvg::FontdbResolver>,
    untrusted: &mut Untrusted,
) -> Result<Loaded, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    if ext == "svg" || ext == "svgz" {
        let resources = match path.parent() {
            Some(dir) if trusted => Resources::Local(dir),
            _ => {
                return untrusted.draw(data, fonts).map(|p| Loaded {
                    icon: Icon::Raster(p),
                    problems: Vec::new(),
                });
            }
        };
        let (tree, problems) = svg_tree(&data, resources, fonts)?;
        return Ok(Loaded {
            icon: Icon::Svg(Box::new(tree)),
            problems: problems
                .into_iter()
                .map(|p| format!("{} : {p}", path.display()))
                .collect(),
        });
    }
    let img = if trusted {
        image::load_from_memory(&data)
    } else {
        decode_untrusted(&data)
    }
    .map_err(|e| e.to_string())?
    .to_rgba8();
    let (w, h) = img.dimensions();
    let mut data = img.into_raw();
    for px in data.as_chunks_mut::<4>().0 {
        let a = px[3] as u16;
        for c in &mut px[..3] {
            *c = ((*c as u16 * a + 127) / 255) as u8;
        }
    }
    let size = tiny_skia::IntSize::from_wh(w, h).ok_or("image vide")?;
    Pixmap::from_vec(data, size)
        .map(|p| Loaded {
            icon: Icon::Raster(p),
            problems: Vec::new(),
        })
        .ok_or_else(|| "image invalide".into())
}

/// Draws `icon` scaled to fit a `box_size` square centred on (`cx`, `cy`).
fn draw_icon(pix: &mut Pixmap, icon: &Icon, cx: f32, cy: f32, box_size: f32) {
    let (w, h) = match icon {
        Icon::Svg(t) => (t.size().width(), t.size().height()),
        Icon::Raster(p) => (p.width() as f32, p.height() as f32),
    };
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    let k = box_size / w.max(h);
    let t = Transform::from_row(k, 0.0, 0.0, k, cx - w * k / 2.0, cy - h * k / 2.0);
    match icon {
        Icon::Svg(tree) => resvg::render(tree, t, &mut pix.as_mut()),
        Icon::Raster(p) => pix.draw_pixmap(
            0,
            0,
            p.as_ref(),
            &PixmapPaint {
                quality: tiny_skia::FilterQuality::Bicubic,
                ..Default::default()
            },
            t,
            None,
        ),
    }
}

/// A red triangle in the top-right corner: the key has a problem.
fn draw_error_mark(pix: &mut Pixmap, s: f32) {
    let mut pb = tiny_skia::PathBuilder::new();
    pb.move_to(s * 0.62, 0.0);
    pb.line_to(s, 0.0);
    pb.line_to(s, s * 0.38);
    pb.close();
    if let Some(path) = pb.finish() {
        let mut paint = tiny_skia::Paint::default();
        paint.set_color_rgba8(220, 40, 40, 255);
        pix.fill_path(
            &path,
            &paint,
            tiny_skia::FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
}

fn round_corners(pix: &mut Pixmap, radius: f32) {
    let s = pix.width() as f32;
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{s}" height="{s}"><rect width="{s}" height="{s}" rx="{radius}"/></svg>"#
    );
    let Ok(tree) =
        usvg::Tree::from_str(&svg, &usvg::Options::default(), &usvg::Resolvers::default())
    else {
        return;
    };
    let Some(mut shape) = Pixmap::new(pix.width(), pix.height()) else {
        return;
    };
    resvg::render(&tree, Transform::identity(), &mut shape.as_mut());
    pix.apply_mask(&Mask::from_pixmap(shape.as_ref(), MaskType::Alpha));
}

/// Scales the supersampled premultiplied pixmap down and returns straight RGBA.
fn downscale(pix: Pixmap, size: u32) -> RgbaImage {
    let (w, h) = (pix.width(), pix.height());
    let big = RgbaImage::from_raw(w, h, pix.take()).expect("pixmap size");
    let mut img = image::imageops::resize(&big, size, size, image::imageops::FilterType::Lanczos3);
    for px in img.pixels_mut() {
        let a = px[3] as u32;
        if a == 0 {
            px.0 = [0, 0, 0, 0];
        } else if a < 255 {
            for c in &mut px.0[..3] {
                *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    img
}

fn skia_color(c: Color) -> tiny_skia::Color {
    tiny_skia::Color::from_rgba8(c.r, c.g, c.b, c.a)
}

fn hex(c: Color) -> String {
    format!("#{:02x}{:02x}{:02x}", c.r, c.g, c.b)
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn expand_home(p: &str) -> PathBuf {
    match (p.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => Path::new(&home).join(rest),
        _ => PathBuf::from(p),
    }
}

/// The icon theme of the desktop: KDE's setting, else Breeze.
fn desktop_icon_theme() -> String {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".config")));
    let from_kde = config
        .and_then(|c| std::fs::read_to_string(c.join("kdeglobals")).ok())
        .and_then(|text| {
            let mut in_icons = false;
            for line in text.lines().map(str::trim) {
                if line.starts_with('[') {
                    in_icons = line == "[Icons]";
                } else if in_icons && let Some(v) = line.strip_prefix("Theme=") {
                    return Some(v.trim().to_owned());
                }
            }
            None
        });
    from_kde.unwrap_or_else(|| "breeze".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn renderer() -> Renderer {
        Renderer::new(RenderOptions::default())
    }

    #[test]
    fn background_and_corners() {
        let a = Appearance {
            background: Some(Color::rgb(200, 0, 0)),
            ..Default::default()
        };
        let r = renderer().render(&a, Path::new("."), 96);
        assert_eq!(r.image.dimensions(), (96, 96));
        assert!(r.warnings.is_empty());
        assert_eq!(r.image.get_pixel(48, 48).0, [200, 0, 0, 255]);
        assert_eq!(r.image.get_pixel(0, 0).0[3], 0, "corner is transparent");
    }

    #[test]
    fn svg_icon_from_profile_dir_is_drawn() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("dot.svg"),
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><rect width="10" height="10" fill="#00ff00"/></svg>"##,
        )
        .unwrap();
        let a = Appearance {
            icon: Some("dot.svg".into()),
            icon_scale: Some(0.5),
            ..Default::default()
        };
        let r = renderer().render(&a, tmp.path(), 96);
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
        assert_eq!(r.image.get_pixel(48, 48).0, [0, 255, 0, 255]);
        assert_eq!(
            r.image.get_pixel(15, 48).0,
            [0, 0, 0, 255],
            "outside the half-size icon"
        );
    }

    /// A script can draw its key: the icon is SVG markup, here filling the key.
    #[test]
    fn svg_markup_is_an_icon() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100"><rect width="50" height="100" fill="#0000ff"/></svg>"##;
        let a = Appearance {
            icon: Some(svg.into()),
            icon_scale: Some(1.0),
            ..Default::default()
        };
        let mut r = renderer();
        let out = r.render(&a, Path::new("."), 96);
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        assert_eq!(out.image.get_pixel(10, 48).0, [0, 0, 255, 255]);
        assert_eq!(out.image.get_pixel(80, 48).0, [0, 0, 0, 255]);
        // Broken markup is reported like a missing icon.
        let bad = Appearance {
            icon: Some("<svg".into()),
            ..Default::default()
        };
        assert!(!r.render(&bad, Path::new("."), 96).warnings.is_empty());
        // The cache of markup stays bounded.
        for i in 0..MAX_INLINE_ICONS * 2 {
            let a = Appearance {
                icon: Some(svg.replace("50", &i.to_string())),
                ..Default::default()
            };
            r.render(&a, Path::new("."), 8);
        }
        assert!(r.inline.len() <= MAX_INLINE_ICONS);
    }

    /// A downloaded SVG (a site's icon in the cache) or one written by a script
    /// cannot make the renderer read a local file; an SVG chosen locally can,
    /// in the profile or in an icon library outside it, and embedded images
    /// work everywhere.
    #[test]
    fn only_downloaded_svgs_lose_local_images() {
        let tmp = tempfile::tempdir().unwrap();
        let (profile, cache) = (tmp.path().join("profil"), tmp.path().join("cache"));
        let library = tmp.path().join("bibliotheque");
        for d in [&profile, &cache, &library] {
            std::fs::create_dir_all(d).unwrap();
        }
        let red = tmp.path().join("rouge.png");
        image::RgbaImage::from_pixel(4, 4, image::Rgba([255, 0, 0, 255]))
            .save(&red)
            .unwrap();
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="10" height="10"><image width="10" height="10" xlink:href="{}"/></svg>"#,
            red.display()
        );
        std::fs::write(profile.join("local.svg"), &svg).unwrap();
        std::fs::write(library.join("perso.svg"), &svg).unwrap();
        // A neighbouring image, named relatively, as icon libraries do.
        image::RgbaImage::from_pixel(4, 4, image::Rgba([0, 255, 0, 255]))
            .save(library.join("voisin.png"))
            .unwrap();
        std::fs::write(
            library.join("relatif.svg"),
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="10" height="10"><image width="10" height="10" xlink:href="voisin.png"/></svg>"#,
        )
        .unwrap();
        std::fs::write(cache.join("site.svg"), &svg).unwrap();
        let mut embedded = Vec::new();
        image::RgbaImage::from_pixel(4, 4, image::Rgba([0, 0, 255, 255]))
            .write_to(
                &mut std::io::Cursor::new(&mut embedded),
                image::ImageFormat::Png,
            )
            .unwrap();
        let b64 = base64(&embedded);
        std::fs::write(
            cache.join("embarque.svg"),
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="10" height="10"><image width="10" height="10" xlink:href="data:image/png;base64,{b64}"/></svg>"#
            ),
        )
        .unwrap();

        let centre = |icon: String| {
            let a = Appearance {
                icon: Some(icon),
                icon_scale: Some(1.0),
                ..Default::default()
            };
            let mut r = renderer();
            r.set_downloads_dir(Some(cache.clone()));
            let r = r.render(&a, &profile, 96);
            r.image.get_pixel(48, 48).0
        };
        assert_eq!(centre("local.svg".into()), [255, 0, 0, 255]);
        let path = |p: PathBuf| p.display().to_string();
        assert_eq!(centre(path(library.join("perso.svg"))), [255, 0, 0, 255]);
        assert_eq!(centre(path(library.join("relatif.svg"))), [0, 255, 0, 255]);
        assert_eq!(
            centre("../bibliotheque/relatif.svg".into()),
            [0, 255, 0, 255]
        );
        assert_eq!(
            centre(cache.join("site.svg").display().to_string()),
            [0, 0, 0, 255]
        );
        assert_eq!(centre("../cache/site.svg".into()), [0, 0, 0, 255]);
        assert_eq!(
            centre(path(library.join("../cache/./site.svg"))),
            [0, 0, 0, 255]
        );
        // Through a link to the cache too.
        std::os::unix::fs::symlink(&cache, tmp.path().join("lien")).unwrap();
        assert_eq!(centre("../lien/site.svg".into()), [0, 0, 0, 255]);
        assert_eq!(centre(svg.clone()), [0, 0, 0, 255]);
        assert_eq!(
            centre(cache.join("embarque.svg").display().to_string()),
            [0, 0, 255, 255]
        );
    }

    /// An image that a local SVG refers to and that cannot be loaded is a
    /// problem of each key showing the icon; the same reference in a
    /// downloaded SVG or in markup is refused on purpose, which is none.
    #[test]
    fn images_missing_from_a_local_svg_are_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let (profile, cache) = (tmp.path().join("profil"), tmp.path().join("cache"));
        for d in [&profile, &cache] {
            std::fs::create_dir_all(d).unwrap();
        }
        let svg = |href: &str| {
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="10" height="10"><image width="10" height="10" xlink:href="{href}"/></svg>"#
            )
        };
        std::fs::write(profile.join("trou.svg"), svg("voisin.png")).unwrap();
        std::fs::write(profile.join("faux.svg"), svg("data:image/bmp;base64,AAAA")).unwrap();
        image::RgbaImage::from_pixel(4, 4, image::Rgba([0, 255, 0, 255]))
            .save(profile.join("present.png"))
            .unwrap();
        std::fs::write(profile.join("plein.svg"), svg("present.png")).unwrap();
        std::fs::write(cache.join("site.svg"), svg("voisin.png")).unwrap();
        std::fs::write(cache.join("ailleurs.svg"), svg("/etc/hostname")).unwrap();

        let mut r = renderer();
        r.set_downloads_dir(Some(cache.clone()));
        let mut draw = |icon: String| {
            let a = Appearance {
                icon: Some(icon),
                ..Default::default()
            };
            let out = r.render(&a, &profile, 48);
            assert!(out.warnings.is_empty(), "{:?}", out.warnings);
            out.resource_warnings
        };
        for _ in 0..2 {
            // Every key with the icon has the problem, the icon loaded once.
            let w = draw("trou.svg".into());
            assert_eq!(w.len(), 1, "{w:?}");
            assert!(
                w[0].contains("trou.svg") && w[0].contains("« voisin.png »"),
                "{w:?}"
            );
        }
        let w = draw("faux.svg".into());
        assert!(w.len() == 1 && w[0].contains("image/bmp"), "{w:?}");
        assert_eq!(draw("plein.svg".into()), Vec::<String>::new());
        let path = |p: PathBuf| p.display().to_string();
        assert_eq!(draw(path(cache.join("site.svg"))), Vec::<String>::new());
        assert_eq!(draw(path(cache.join("ailleurs.svg"))), Vec::<String>::new());
        assert_eq!(draw(svg("voisin.png")), Vec::<String>::new());
        assert_eq!(r.icons.len(), 5, "each file loaded once");
    }

    /// An image of a local SVG whose header reads but whose pixels do not
    /// decode (a truncated file), referenced or embedded, is reported as one
    /// that is missing: resvg would skip it when drawing.
    #[test]
    fn broken_images_of_a_local_svg_are_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (w, h) = (16u32, 16u32);
        let pixels = image::RgbaImage::from_fn(w, h, |x, y| {
            image::Rgba([(x * 16) as u8, (y * 16) as u8, 90, 255])
        });
        let encoded = |format: image::ImageFormat| {
            let mut out = Vec::new();
            image::DynamicImage::ImageRgba8(pixels.clone())
                .to_rgb8()
                .write_to(&mut std::io::Cursor::new(&mut out), format)
                .unwrap();
            out
        };
        let mut gif_data = Vec::new();
        {
            let mut rgba = pixels.clone().into_raw();
            let frame = gif::Frame::from_rgba(w as u16, h as u16, &mut rgba);
            let mut e = gif::Encoder::new(&mut gif_data, w as u16, h as u16, &[]).unwrap();
            e.write_frame(&frame).unwrap();
        }
        let mut webp_data = Vec::new();
        image_webp::WebPEncoder::new(&mut webp_data)
            .encode(pixels.as_raw(), w, h, image_webp::ColorType::Rgba8)
            .unwrap();
        let images = [
            ("png", encoded(image::ImageFormat::Png)),
            ("jpg", encoded(image::ImageFormat::Jpeg)),
            ("gif", gif_data),
            ("webp", webp_data),
        ];
        let svg = |href: &str| {
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="10" height="10"><image width="10" height="10" xlink:href="{href}"/></svg>"#
            )
        };
        let mut r = renderer();
        let mut draw = |name: &str, svg: String| {
            std::fs::write(dir.join(name), svg).unwrap();
            let a = Appearance {
                icon: Some(name.into()),
                ..Default::default()
            };
            r.render(&a, dir, 48).resource_warnings
        };
        for (ext, data) in images {
            let mime = if ext == "jpg" { "jpeg" } else { ext };
            // Whole, the image is drawn without a word.
            std::fs::write(dir.join(format!("bon.{ext}")), &data).unwrap();
            let w = draw(&format!("bon-{ext}.svg"), svg(&format!("bon.{ext}")));
            assert!(w.is_empty(), "{ext}: {w:?}");
            let inline = format!("data:image/{mime};base64,{}", base64(&data));
            let w = draw(&format!("bon-data-{ext}.svg"), svg(&inline));
            assert!(w.is_empty(), "{ext}: {w:?}");
            // Cut short: its header still reads.
            let cut = &data[..data.len() * 2 / 3];
            std::fs::write(dir.join(format!("coupe.{ext}")), cut).unwrap();
            let w = draw(&format!("coupe-{ext}.svg"), svg(&format!("coupe.{ext}")));
            assert!(
                w.len() == 1 && w[0].contains(&format!("« coupe.{ext} »")),
                "{ext}: {w:?}"
            );
            let inline = format!("data:image/{mime};base64,{}", base64(cut));
            let w = draw(&format!("coupe-data-{ext}.svg"), svg(&inline));
            assert!(
                w.len() == 1 && w[0].contains(&format!("image/{mime}")),
                "{ext}: {w:?}"
            );
        }
    }

    /// A raster icon the user did not choose is not decoded past
    /// MAX_UNTRUSTED_SIDE; the same file in the profile is.
    #[test]
    fn huge_untrusted_rasters_are_not_decoded() {
        let tmp = tempfile::tempdir().unwrap();
        let (profile, icons) = (tmp.path().join("profil"), tmp.path().join("apps"));
        for d in [&profile, &icons] {
            std::fs::create_dir_all(d).unwrap();
        }
        let side = MAX_UNTRUSTED_SIDE + 1;
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(side, side, image::Rgba([255, 0, 0, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        assert_eq!(raster_dimensions(&png), Some((side, side)));
        std::fs::write(profile.join("grand.png"), &png).unwrap();
        std::fs::write(icons.join("grand.png"), &png).unwrap();
        let mut r = renderer();
        r.set_plugin_icons_dir(Some(icons.clone()));
        let mut centre = |icon: String| {
            let a = Appearance {
                icon: Some(icon),
                icon_scale: Some(1.0),
                ..Default::default()
            };
            r.render(&a, &profile, 48).image.get_pixel(24, 24).0
        };
        assert_eq!(centre("grand.png".into()), [255, 0, 0, 255]);
        assert_eq!(
            centre(icons.join("grand.png").display().to_string()),
            [0, 0, 0, 255]
        );
        // The same image embedded in an SVG.
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="10" height="10"><image width="10" height="10" xlink:href="data:image/png;base64,{}"/></svg>"#,
            base64(&png)
        );
        std::fs::write(profile.join("grand.svg"), &svg).unwrap();
        std::fs::write(icons.join("grand.svg"), &svg).unwrap();
        assert_eq!(centre("grand.svg".into()), [255, 0, 0, 255]);
        assert_eq!(
            centre(icons.join("grand.svg").display().to_string()),
            [0, 0, 0, 255]
        );
        // And as a WebP, which the image crate does not read here.
        let pixels = image::RgbaImage::from_pixel(side, side, image::Rgba([255, 0, 0, 255]));
        let mut webp = Vec::new();
        image_webp::WebPEncoder::new(&mut webp)
            .encode(pixels.as_raw(), side, side, image_webp::ColorType::Rgba8)
            .unwrap();
        assert_eq!(raster_dimensions(&webp), Some((side, side)));
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="10" height="10"><image width="10" height="10" xlink:href="data:image/webp;base64,{}"/></svg>"#,
            base64(&webp)
        );
        std::fs::write(profile.join("grand-webp.svg"), &svg).unwrap();
        std::fs::write(icons.join("grand-webp.svg"), &svg).unwrap();
        assert_eq!(centre("grand-webp.svg".into()), [255, 0, 0, 255]);
        assert_eq!(
            centre(icons.join("grand-webp.svg").display().to_string()),
            [0, 0, 0, 255]
        );
    }

    /// An SVG the user did not choose has a bounded cost: no compressed data,
    /// which a small file can blow up, and a few images only, however often
    /// `<use>` repeats one. The same SVG in the profile is drawn whole.
    #[test]
    fn untrusted_svgs_have_bounded_images() {
        let tmp = tempfile::tempdir().unwrap();
        let (profile, icons) = (tmp.path().join("profil"), tmp.path().join("apps"));
        for d in [&profile, &icons] {
            std::fs::create_dir_all(d).unwrap();
        }
        let mut r = renderer();
        r.set_plugin_icons_dir(Some(icons.clone()));
        // Red pixels at (`x`, 24) of the 48-pixel key, from the profile and
        // from a plugin.
        let mut red = |name: &str, svg: &[u8], x: u32| {
            std::fs::write(profile.join(name), svg).unwrap();
            std::fs::write(icons.join(name), svg).unwrap();
            [name.into(), icons.join(name).display().to_string()].map(|icon| {
                let a = Appearance {
                    icon: Some(icon),
                    icon_scale: Some(1.0),
                    ..Default::default()
                };
                r.render(&a, &profile, 48).image.get_pixel(x, 24).0 == [255, 0, 0, 255]
            })
        };

        let plain = r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><rect width="10" height="10" fill="red"/></svg>"#;
        let embed = |data: &[u8]| {
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><image width="10" height="10" href="data:image/svg+xml;base64,{}"/></svg>"#,
                base64(data)
            )
        };
        let zipped = gzip(plain.as_bytes());
        assert_eq!(
            red("svg.svg", embed(plain.as_bytes()).as_bytes(), 24),
            [true; 2]
        );
        assert_eq!(
            red("svgz.svg", embed(&zipped).as_bytes(), 24),
            [true, false]
        );
        assert_eq!(red("tout.svg", &zipped, 24), [true, false]);

        // A PNG within the limits, once by itself then repeated to the right:
        // the last one is past the limit.
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(16, 16, image::Rgba([255, 0, 0, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let repeated = |count: usize| {
            let uses: String = (1..count)
                .map(|i| {
                    format!(
                        r##"<use href="#i" x="{}"/>"##,
                        if i + 1 == count { 24 } else { 0 }
                    )
                })
                .collect();
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="48" height="48"><image id="i" width="24" height="48" preserveAspectRatio="none" href="data:image/png;base64,{}"/>{uses}</svg>"#,
                base64(&png)
            )
        };
        let (few, many) = (
            repeated(MAX_UNTRUSTED_IMAGES),
            repeated(MAX_UNTRUSTED_IMAGES + 1),
        );
        assert_eq!(red("peu.svg", few.as_bytes(), 36), [true; 2]);
        assert_eq!(red("trop.svg", many.as_bytes(), 12), [true; 2]);
        assert_eq!(red("trop.svg", many.as_bytes(), 36), [true, false]);

        // Shapes only: `<use>` of `<use>`, in the icon or in an SVG it embeds.
        let nested = |levels: usize| {
            let groups: String = (1..=levels)
                .map(|l| {
                    let uses = format!(r##"<use href="#g{}"/>"##, l - 1).repeat(10);
                    format!(r#"<g id="g{l}">{uses}</g>"#)
                })
                .collect();
            format!(
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><defs><path id="g0" d="M0 0h10v10H0z" fill="red"/>{groups}</defs><use href="#g{levels}"/></svg>"##
            )
        };
        assert_eq!(red("cent.svg", nested(2).as_bytes(), 24), [true; 2]);
        assert_eq!(red("mille.svg", nested(3).as_bytes(), 24), [true, false]);
        let embedded = embed(nested(3).as_bytes());
        assert_eq!(red("inclus.svg", embedded.as_bytes(), 24), [true, false]);
        // All those it embeds, together: the last is one too many.
        let hundreds = |inside: &str, last: &str| {
            let image = |svg: &str, x: u32| {
                let data = base64(svg.as_bytes());
                format!(
                    r#"<image x="{x}" width="24" height="48" preserveAspectRatio="none" href="data:image/svg+xml;base64,{data}"/>"#
                )
            };
            let fill = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10">{inside}</svg>"#
            );
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="48" height="48">{}{}</svg>"#,
                image(&fill, 0).repeat(4),
                image(last, 24)
            )
        };
        let shapes = |last: usize| {
            let last = plain.replace("<rect", &format!("{}<rect", "<g/>".repeat(last)));
            hundreds(&"<g/>".repeat(300), &last)
        };
        assert_eq!(red("cinq.svg", shapes(700).as_bytes(), 36), [true; 2]);
        let past = shapes(900);
        assert_eq!(red("elements.svg", past.as_bytes(), 36), [true, false]);
        let outline = plain.replace(
            "<rect",
            &format!(r#"<path d="{}"/><rect"#, "a".repeat(400_000)),
        );
        let past = hundreds(&format!(r#"<path d="{}"/>"#, "a".repeat(400_000)), &outline);
        assert_eq!(red("traces.svg", past.as_bytes(), 36), [true, false]);
        assert!(expanded(nested(6).as_bytes()).is_err());
        let cycle = r##"<svg><g id="a"><use href="#b"/></g><g id="b"><use href="#a"/></g></svg>"##;
        assert!(expanded(cycle.as_bytes()).is_err());
        let deep = "<g>".repeat(5000) + &"</g>".repeat(5000);
        assert!(expanded(deep.as_bytes()).is_err());
    }

    /// For the texts of test SVGs: without a family, usvg wants Times New Roman,
    /// which not every machine has.
    const FONT: &str = r#"font-family="'DejaVu Sans', sans-serif""#;

    #[test]
    fn late_drawings_are_not_tried_again() {
        let fonts = Arc::new(usvg::FontdbResolver::system());
        let mut untrusted = Untrusted::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let (end, wait) = std::sync::mpsc::channel::<()>();
        let wait = Arc::new(Mutex::new(wait));
        let mut late = |svg: &str| {
            let (calls, wait) = (calls.clone(), wait.clone());
            let drawn = untrusted.draw_by(svg.into(), &fonts, move |_, _| {
                calls.fetch_add(1, Ordering::Relaxed);
                // Until the end of the test.
                let _ = wait.lock().map(|w| w.recv());
                Err("fini".into())
            });
            drawn.unwrap_err()
        };
        for n in 1..=MAX_OVERDUE {
            let e = late(&n.to_string());
            assert!(e.contains("trop long"), "{e}");
        }
        let e = late("1");
        assert!(e.contains("trop long"), "{e}");
        let e = late("another");
        assert!(e.contains("encore en cours"), "{e}");
        drop(end);
        // Each once, however long the threads took to start.
        while untrusted.running.load(Ordering::Relaxed) > 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(calls.load(Ordering::Relaxed), MAX_OVERDUE);
    }

    /// Small SVGs that take long to draw, by references repeated for each
    /// shape or by a long text, hold up the caller for a bounded time, once.
    #[test]
    fn untrusted_svgs_are_drawn_in_a_bounded_time() {
        let tmp = tempfile::tempdir().unwrap();
        let shapes = r#"<rect width="48" height="48" fill="red" opacity=".9"/>"#.repeat(400);
        let each = |def: &str, attribute: &str| {
            let users = format!(r#"<rect width="48" height="48" {attribute}/>"#).repeat(400);
            format!("<defs>{def}</defs>{users}")
        };
        let cases = [
            (
                "clip",
                each(
                    &format!(r#"<clipPath id="r">{shapes}</clipPath>"#),
                    r##"clip-path="url(#r)""##,
                ),
            ),
            (
                "mask",
                each(
                    &format!(r#"<mask id="r">{shapes}</mask>"#),
                    r##"mask="url(#r)""##,
                ),
            ),
            (
                "filter",
                each(
                    &format!(
                        r##"<g id="g">{shapes}</g><filter id="r"><feImage href="#g"/></filter>"##
                    ),
                    r##"filter="url(#r)""##,
                ),
            ),
            (
                "text",
                format!("<text {FONT}>{}</text>", "é".repeat(250_000)),
            ),
        ];
        for (name, body) in cases {
            let svg = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="48" height="48">{body}</svg>"#
            );
            let path = tmp.path().join(format!("{name}.svg"));
            std::fs::write(&path, svg).unwrap();
            let mut r = renderer();
            r.set_plugin_icons_dir(Some(tmp.path().to_path_buf()));
            // The fonts are loaded first, in their own time.
            let _ = r.text_tree("a", TextPosition::Top, 9.0, Color::WHITE, false, 48.0);
            let a = Appearance {
                icon: Some(path.display().to_string()),
                ..Default::default()
            };
            let draw = |r: &mut Renderer| {
                let start = std::time::Instant::now();
                r.render(&a, tmp.path(), 48);
                start.elapsed()
            };
            let first = draw(&mut r);
            assert!(first < UNTRUSTED_SVG_TIME * 4, "{name}: {first:?}");
            let refused = r.untrusted.refused.len();
            r.clear_cache();
            let again = draw(&mut r);
            assert!(
                refused == 0 || again < UNTRUSTED_SVG_TIME,
                "{name}: tried again, {again:?}"
            );
        }
    }

    /// Patterns are refused wherever something is painted with one, not where
    /// they are only defined: the tile here would take 4 GB.
    #[test]
    fn untrusted_svgs_have_no_patterns() {
        let svg = |body: &str| {
            format!(
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="48" height="48"><defs><pattern id="p" patternUnits="userSpaceOnUse" width="5000" height="5000"><rect width="5000" height="5000"/></pattern></defs>{body}</svg>"##
            )
        };
        let rect = |attributes: &str| format!(r#"<rect width="48" height="48" {attributes}/>"#);
        let painted = rect(r##"fill="url(#p)""##);
        let fonts = usvg::FontdbResolver::system();
        let draw = |svg: &str| rasterize(svg.as_bytes(), &fonts).map(|_| ());
        assert_eq!(draw(&svg(&rect(""))), Ok(()), "defined only");
        let hidden = format!(r#"<g display="none">{painted}</g>"#);
        assert_eq!(draw(&svg(&hidden)), Ok(()), "not drawn");
        for (name, body) in [
            ("fill", painted.clone()),
            ("stroke", rect(r##"stroke="url(#p)""##)),
            ("style", rect(r##"style="fill: url('#p')""##)),
            (
                "mask",
                format!(
                    r##"<mask id="m">{painted}</mask>{}"##,
                    rect(r##"mask="url(#m)""##)
                ),
            ),
            (
                "mask of a mask of a mask",
                format!(
                    r##"<mask id="a">{painted}</mask><mask id="b" mask="url(#a)">{0}</mask><mask id="c" mask="url(#b)">{0}</mask>{1}"##,
                    rect(r#"fill="white""#),
                    rect(r##"mask="url(#c)""##)
                ),
            ),
            (
                "filter",
                format!(
                    r##"<g id="g">{painted}</g><filter id="f"><feImage href="#g"/></filter>{}"##,
                    rect(r##"filter="url(#f)""##)
                ),
            ),
        ] {
            let e = draw(&svg(&body)).expect_err(name);
            assert!(e.contains("motif"), "{name}: {e}");
        }
        let image = base64(svg(&painted).as_bytes());
        let embedded = svg(&format!(
            r#"<image width="48" height="48" href="data:image/svg+xml;base64,{image}"/>"#
        ));
        let e = draw(&embedded).expect_err("embedded");
        assert!(e.contains("motif"), "embedded: {e}");
        // usvg drops a text for which it finds no font, and its pattern too.
        let text = |fill: &str| svg(&format!(r#"<text y="40" {FONT} fill="{fill}">a</text>"#));
        let plain = rasterize(text("red").as_bytes(), &fonts).unwrap();
        if plain.data().iter().any(|&b| b != 0) {
            let e = draw(&text("url(#p)")).expect_err("text");
            assert!(e.contains("motif"), "text: {e}");
        }
    }

    /// Counts the bytes each thread holds, to compare [`Memory`] to resvg.
    mod counted {
        use std::alloc::{GlobalAlloc, Layout, System};
        use std::cell::Cell;

        thread_local! {
            /// Bytes held now, and at most since [`peak`] started.
            static HELD: Cell<(i64, i64)> = const { Cell::new((0, 0)) };
        }

        fn add(bytes: i64) {
            // The thread may be ending.
            let _ = HELD.try_with(|h| {
                let (now, most) = h.get();
                h.set((now + bytes, most.max(now + bytes)));
            });
        }

        /// Most bytes that `f` holds at once.
        pub fn peak(f: impl FnOnce()) -> u64 {
            let start = HELD.get().0;
            HELD.set((start, start));
            f();
            (HELD.get().1 - start) as u64
        }

        struct Counted;

        // SAFETY: everything is left to the system's allocator.
        unsafe impl GlobalAlloc for Counted {
            unsafe fn alloc(&self, l: Layout) -> *mut u8 {
                add(l.size() as i64);
                unsafe { System.alloc(l) }
            }
            unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
                add(l.size() as i64);
                unsafe { System.alloc_zeroed(l) }
            }
            unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
                add(-(l.size() as i64));
                unsafe { System.dealloc(p, l) }
            }
            unsafe fn realloc(&self, p: *mut u8, l: Layout, size: usize) -> *mut u8 {
                add(size as i64 - l.size() as i64);
                unsafe { System.realloc(p, l, size) }
            }
        }

        #[global_allocator]
        static COUNTED: Counted = Counted;
    }

    /// Covers the whole layer it is drawn on, however large.
    const WIDE: &str = r#"<rect width="9000" height="9000" fill="white"/>"#;

    fn svg48(body: &str) -> String {
        format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="48" height="48">{body}</svg>"#)
    }

    /// A group with this filter, `f`, and these attributes.
    fn filtered(steps: &str, attributes: &str) -> String {
        format!(r##"<filter id="f">{steps}</filter><g filter="url(#f)" {attributes}>{WIDE}</g>"##)
    }

    /// `n` elements `tag`, `m0`, `m1`…, each with `attribute` naming the next.
    fn chain(tag: &str, attribute: &str, n: usize) -> String {
        (0..n)
            .map(|i| {
                let next = match i + 1 {
                    end if end == n => String::new(),
                    next => format!(r##"{attribute}="url(#m{next})""##),
                };
                format!(r#"<{tag} id="m{i}" {next}>{WIDE}</{tag}>"#)
            })
            .collect()
    }

    /// Same, the reference being on what the element contains.
    fn nest(tag: &str, attribute: &str, n: usize) -> String {
        (0..n)
            .map(|i| {
                let next = match i + 1 {
                    end if end == n => String::new(),
                    next => format!(r##"{attribute}="url(#m{next})""##),
                };
                let content = format!(r#"<rect width="9000" height="9000" fill="white" {next}/>"#);
                format!(r#"<{tag} id="m{i}">{content}</{tag}>"#)
            })
            .collect()
    }

    /// An SVG image, with a filter.
    fn embedded() -> String {
        let image = base64(svg48(&filtered(OFFSET, "")).as_bytes());
        format!(r#"<image width="48" height="48" href="data:image/svg+xml;base64,{image}"/>"#)
    }

    const ROUND: &str = r#"fill="none" stroke="red" stroke-width=".5" stroke-linecap="round" stroke-linejoin="round""#;

    /// An outline of `n` points.
    fn zigzag(n: usize) -> String {
        format!("M0 0{}", "L9 9 0 3".repeat(n / 2))
    }

    const OFFSET: &str = r#"<feOffset dx="1"/>"#;
    const MASKED: &str = r##"mask="url(#m0)""##;
    const CLIPPED: &str = r##"clip-path="url(#m0)""##;

    /// What an untrusted SVG needs to be drawn, without drawing it: a test that
    /// fails must not fill the memory of the computer.
    fn estimate(svg: &str) -> Result<u64, String> {
        // On as much stack as [`Untrusted::draw`] gives.
        let estimate = || {
            let fonts = usvg::FontdbResolver::system();
            let (tree, _) = svg_tree(svg.as_bytes(), Resources::Downloaded, &fonts)?;
            let (scale, w, h) = untrusted_size(&tree);
            let mut memory = Memory::default();
            memory.tree(&tree, scale, w, h)?;
            Ok(memory.peak)
        };
        std::thread::scope(|s| {
            let thread = std::thread::Builder::new().stack_size(8 << 20);
            thread.spawn_scoped(s, estimate).unwrap().join().unwrap()
        })
    }

    /// The estimate that keeps the daemon from running out of memory holds for
    /// the resvg in use: a new version may keep more images.
    #[test]
    fn the_memory_of_a_drawing_is_not_underestimated() {
        let steps = OFFSET.repeat(MAX_FILTER_STEPS);
        let fan = format!(
            r#"{0}<feMerge>{1}</feMerge>"#,
            (1..MAX_FILTER_STEPS)
                .map(|i| format!(
                    r#"<feGaussianBlur in="SourceAlpha" stdDeviation="{i}" result="r{i}"/>"#
                ))
                .collect::<String>(),
            (1..MAX_FILTER_STEPS)
                .map(|i| format!(r#"<feMergeNode in="r{i}"/>"#))
                .collect::<String>()
        );
        let matrix = format!(
            r#"<feConvolveMatrix order="1 1000" kernelMatrix="{}"/>"#,
            "1 ".repeat(1000)
        );
        let cases = [
            ("plain", WIDE.to_string()),
            (
                "groups",
                format!(
                    "{}{WIDE}{}",
                    r#"<g opacity=".9">"#.repeat(9),
                    "</g>".repeat(9)
                ),
            ),
            (
                "masks",
                format!("{}{}", chain("mask", "mask", 9), filtered(OFFSET, MASKED)),
            ),
            (
                "masks inside",
                format!("{}{}", nest("mask", "mask", 9), filtered(OFFSET, MASKED)),
            ),
            (
                "clips",
                format!(
                    "{}{}",
                    chain("clipPath", "clip-path", 9),
                    filtered(OFFSET, CLIPPED)
                ),
            ),
            (
                "clips inside",
                format!(
                    "{}{}",
                    nest("clipPath", "clip-path", 6),
                    filtered(OFFSET, CLIPPED)
                ),
            ),
            (
                "skewed masks",
                format!(
                    r#"{}{}"#,
                    chain("mask", "mask", 3),
                    filtered(OFFSET, &format!(r#"{MASKED} transform="skewX(30)""#))
                ),
            ),
            ("steps", filtered(&steps, "")),
            ("many results", filtered(&fan, "")),
            ("matrix", filtered(&matrix, "")),
            ("morphology", filtered(r#"<feMorphology radius="20"/>"#, "")),
            (
                "blur",
                filtered(r#"<feGaussianBlur stdDeviation="30"/>"#, ""),
            ),
            (
                "shadow",
                filtered(r#"<feDropShadow dx="2" dy="2" stdDeviation="3"/>"#, ""),
            ),
            (
                "image in a filter",
                format!(
                    r##"<g id="g">{WIDE}<g opacity=".5">{WIDE}</g></g>{}"##,
                    filtered(r##"<feImage href="#g"/>"##, "")
                ),
            ),
            ("embedded", embedded()),
            (
                "outline",
                format!(r#"{WIDE}<path d="{}" {ROUND}/>"#, zigzag(5000)),
            ),
            (
                "dashes",
                format!(r#"{WIDE}<path d="M0 0H48V48Z" stroke-dasharray=".02" {ROUND}/>"#),
            ),
        ];
        for (name, body) in cases {
            let svg = svg48(&body);
            let estimate = estimate(&svg).expect(name);
            let fonts = usvg::FontdbResolver::system();
            let (tree, _) = svg_tree(svg.as_bytes(), Resources::Downloaded, &fonts).unwrap();
            let (scale, w, h) = untrusted_size(&tree);
            let real = counted::peak(|| {
                let mut pix = Pixmap::new(w, h).unwrap();
                resvg::render(&tree, scale, &mut pix.as_mut());
            });
            // What is drawn with, as the buffers of tiny-skia, is not counted.
            assert!(
                real <= estimate + (64 << 10),
                "{name}: {real} bytes held, {estimate} expected"
            );
            assert!(real > 400_000, "{name}: {real} bytes held, nothing drawn?");
        }
    }

    /// What needs images far larger than the icon, or many of them, is refused
    /// before anything is drawn: up to 100 GB here.
    #[test]
    fn untrusted_svgs_have_a_bounded_memory() {
        let skewed = |masks: usize| {
            format!(
                "{}{}",
                chain("mask", "mask", masks),
                filtered(OFFSET, &format!(r#"{MASKED} transform="skewX(71)""#))
            )
        };
        let nested = |n: usize, attributes: &str| {
            let blur = r#"<filter id="f"><feGaussianBlur stdDeviation="1"/></filter>"#;
            let group = format!(r##"<g filter="url(#f)" {attributes}>{WIDE}"##);
            format!("{blur}{}{}", group.repeat(n), "</g>".repeat(n))
        };
        for (name, body) in [
            ("one filter", nested(1, "")),
            ("filters", nested(4, "")),
            ("rotated", nested(1, r#"transform="rotate(30)""#)),
            ("skewed", nested(1, r#"transform="skewX(30)""#)),
            (
                "mask",
                format!("{}{}", chain("mask", "mask", 3), filtered(OFFSET, MASKED)),
            ),
            (
                "clip",
                format!(
                    "{}{}",
                    chain("clipPath", "clip-path", 3),
                    filtered(OFFSET, CLIPPED)
                ),
            ),
            (
                "large clip made small",
                format!(
                    r##"<clipPath id="c" transform="scale(1e-7)"><path d="M0 0H9e8V9e8z"/></clipPath><g clip-path="url(#c)">{WIDE}</g>"##
                ),
            ),
            (
                "short dashes apart",
                format!(
                    r#"<path d="{}" stroke="red" stroke-dasharray=".1"/>"#,
                    "M0 0h1M4000 0h1".repeat(100)
                ),
            ),
            // Without a filter, no layer is larger than the icon.
            (
                "long chain",
                format!(r#"{}<g {MASKED}>{WIDE}</g>"#, chain("mask", "mask", 100)),
            ),
        ] {
            assert!(estimate(&svg48(&body)).is_ok(), "{name}");
        }
        let matrix = format!(
            r#"<feConvolveMatrix order="1 8000" kernelMatrix="{}"/>"#,
            "1 ".repeat(8000)
        );
        for (name, body) in [
            (
                "masks",
                format!(
                    "{}{}",
                    chain("mask", "mask", 1000),
                    filtered(OFFSET, MASKED)
                ),
            ),
            (
                "clips",
                format!(
                    "{}{}",
                    chain("clipPath", "clip-path", 1000),
                    filtered(OFFSET, CLIPPED)
                ),
            ),
            (
                "masks inside",
                format!("{}{}", nest("mask", "mask", 100), filtered(OFFSET, MASKED)),
            ),
            (
                "clips inside",
                format!(
                    "{}{}",
                    nest("clipPath", "clip-path", 100),
                    filtered(OFFSET, CLIPPED)
                ),
            ),
            ("skewed mask", skewed(1)),
            ("skewed masks", skewed(20)),
            ("filters", nested(500, "")),
            ("skewed filter", nested(1, r#"transform="skewX(89.99)""#)),
            (
                "skewed little by little",
                nested(3, r#"transform="skewX(50)""#),
            ),
            (
                "skewed around",
                format!(r#"<g transform="skewX(89.99)">{}</g>"#, nested(1, "")),
            ),
            ("matrix", filtered(&matrix, "")),
            (
                "dashes",
                format!(r#"<path d="M0 0H48" stroke-dasharray=".00005" {ROUND}/>"#),
            ),
            (
                "outline",
                format!(r#"<path d="{}" {ROUND}/>"#, zigzag(150_000)),
            ),
            (
                "list of dashes started again",
                format!(
                    r#"<path d="{}" stroke="red" stroke-dasharray="{}9e8"/>"#,
                    "M0 0h90".repeat(400),
                    ".01 ".repeat(3601)
                ),
            ),
            (
                "enlarged",
                format!(r#"<path d="M0 0C10 0 10 10 0 10" transform="scale(1e6)" {ROUND}/>"#),
            ),
            (
                "large",
                format!(r#"<path d="M0 0C9e5 0 9e5 9e5 0 9e5" {ROUND}/>"#),
            ),
            ("disc", r#"<circle r="999999999"/>"#.into()),
            (
                "clip made large",
                format!(
                    r##"<clipPath id="c" transform="scale(1e8)">{WIDE}</clipPath><g clip-path="url(#c)">{WIDE}</g>"##
                ),
            ),
            (
                "long joins",
                r#"<path d="M23 45L24 25L38 44L30 33L37 3" stroke="red" stroke-width="2" stroke-linejoin="miter-clip" stroke-miterlimit="1e6"/>"#
                    .into(),
            ),
            (
                "drawn in a filter",
                format!(
                    r##"{}<g id="g" {MASKED}>{WIDE}</g>{}"##,
                    chain("mask", "mask", 100),
                    filtered(r##"<feImage href="#g"/>"##, "")
                        .replace(r#"id="f""#, r#"id="h""#)
                        .replace("#f", "#h")
                ),
            ),
            (
                "embedded in a filter",
                format!(
                    r##"<filter id="f">{OFFSET}</filter><g filter="url(#f)">{WIDE}{}</g>"##,
                    embedded()
                ),
            ),
        ] {
            let e = estimate(&svg48(&body)).expect_err(name);
            // The longest chains have too many elements first.
            assert!(
                ["mémoire", "éléments", "trop grand"]
                    .iter()
                    .any(|w| e.contains(w)),
                "{name}: {e}"
            );
        }
        // What is decoded or drawn apart is counted.
        let plain = estimate(&svg48(WIDE)).unwrap();
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbaImage::new(1, 1)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let png = format!(
            r#"<image width="9" height="9" href="data:image/png;base64,{}"/>"#,
            base64(png.get_ref())
        );
        assert!(estimate(&svg48(&png)).unwrap() >= (12 << 20) + 4 * 320 * 320);
        let svg = base64(svg48(WIDE).as_bytes());
        let svg =
            format!(r#"<image width="48" height="48" href="data:image/svg+xml;base64,{svg}"/>"#);
        assert!(estimate(&svg48(&svg)).unwrap() >= plain + 4 * 320 * 320);
        let text = |n: usize| {
            let text = "a".repeat(n);
            let svg = svg48(&format!(
                r#"<text y="40" {FONT} stroke="red">{text}</text>"#
            ));
            estimate(&svg).unwrap()
        };
        // Unless there is no font.
        let (one, many) = (text(1), text(100));
        assert!(one == text(0) || many > one + 100 * STROKED_POINT);

        let steps = filtered(&OFFSET.repeat(600), "");
        assert!(expanded(svg48(&steps).as_bytes()).is_err_and(|e| e.contains("étapes")));
    }

    /// usvg copies what is referred to: a file of a few KB is refused before it
    /// parses it into gigabytes. Nothing is parsed here.
    #[test]
    fn untrusted_svgs_are_not_expanded_without_limit() {
        // Each refers twice to the next, by what `refer` writes: 2^22 of them.
        let doubled = |tag: &str, refer: &dyn Fn(usize) -> String| -> String {
            let twice = |i: usize| format!("<g {0}>{WIDE}</g><g {0}>{WIDE}</g>", refer(i));
            let parts: String = (0..22)
                .map(|i| format!(r#"<{tag} id="m{i}">{}</{tag}>"#, twice(i + 1)))
                .collect();
            format!("{parts}{}", twice(0))
        };
        let classes: String = (0..23)
            .map(|i| format!(".c{i}, .other {{ mask: url( '#m{i}' ) }}"))
            .collect();
        let images: String = (0..22)
            .map(|i| {
                let next = format!(r##"<feImage href="#g{}"/>"##, i + 1);
                format!(
                    r##"<filter id="f{i}">{next}{next}</filter><g id="g{i}" filter="url(#f{i})">{WIDE}</g>"##
                )
            })
            .collect();
        let long = zigzag(200_000);
        let uses = |n: usize| r##"<use href="#x"/>"##.repeat(n);
        for (name, body) in [
            (
                "masks",
                doubled("mask", &|i| format!(r##"mask="url(#m{i})""##)),
            ),
            (
                "clips",
                doubled("clipPath", &|i| format!(r##"clip-path="url('#m{i}')""##)),
            ),
            (
                "style",
                doubled("mask", &|i| {
                    format!(r##"style="fill:red; mask : url(#m{i})""##)
                }),
            ),
            (
                "sheet",
                format!(
                    "<style>{classes}</style>{}",
                    doubled("mask", &|i| format!(r#"class="a c{i}""#))
                ),
            ),
            (
                "last of two ids",
                format!(
                    "{}{}",
                    (0..22)
                        .map(|i| format!(r#"<mask id="m{i}"/>"#))
                        .collect::<String>(),
                    doubled("mask", &|i| format!(r##"mask="url(#m{i})""##))
                ),
            ),
            (
                "id in another namespace",
                doubled("mask", &|i| format!(r##"mask="url(#m{i})""##))
                    .replace("<mask id", "<mask xml:id"),
            ),
            (
                "odd ids",
                doubled("mask", &|i| format!(r##"mask="url( '#m){i}')""##))
                    .replace(r#"id="m"#, r#"id="m)"#),
            ),
            (
                "ids with a space",
                doubled("mask", &|i| format!(r##"mask="url(#m{i}&#9;)""##))
                    .replace(r#"">"#, r#"&#9;">"#),
            ),
            (
                "sheet in pieces",
                format!(
                    "<style>{}</style>{}",
                    classes.replace("mask:", "ma<!-- -->sk:"),
                    doubled("mask", &|i| format!(r#"class="c{i}""#))
                ),
            ),
            (
                "sheet after a rule for the reader",
                format!(
                    r#"<style>@import "a.b";/*{{*/{}</style>{}"#,
                    classes.replace(',', "\r,"),
                    doubled("mask", &|i| format!(r#"class="c{i}""#))
                ),
            ),
            (
                "inherit in a style",
                format!(r##"<g mask="url(#m)"><g style="/**/mask:inherit">{WIDE}</g></g>"##),
            ),
            (
                "filter of another filter",
                images.replace(r##"">"##, r##"" href="#g0">"##),
            ),
            (
                "sheet of many selectors",
                format!(
                    "<style>{}{{{}}}</style>",
                    "a,".repeat(4000),
                    "b:c;".repeat(1000)
                ),
            ),
            ("unused", format!("<mask>{}</mask>", "<g/>".repeat(3000))),
            ("arc", r#"<path d="M0 0A1e60 1e60 0 1 1 9 9"/>"#.into()),
            ("circle", r#"<circle r="10000000000"/>"#.into()),
            (
                "large stroke",
                format!(
                    r#"<g stroke="red" stroke-width="1234">{}</g>"#,
                    r#"<path d="M0 0Q0 0 1234567 0"/>"#
                ),
            ),
            (
                "long stroke",
                format!(
                    r#"<path stroke="red" stroke-width="99" d="M0 0{}"/>"#,
                    "T1234567 9".repeat(2000)
                ),
            ),
            ("circle in inches", r#"<circle r="99999999in"/>"#.into()),
            (
                "stroke in proportion",
                r#"<path d="M0 0H9" stroke="red" stroke-width="99em"/>"#.into(),
            ),
            (
                "inherited pattern",
                format!(
                    r##"<pattern id="p">{0}</pattern><g fill="url(#p)">{0}</g>"##,
                    WIDE.repeat(50)
                ),
            ),
            ("relative circle", r#"<circle r="1em"/>"#.into()),
            (
                "rule after a sheet left open",
                format!(
                    "<style>a{{</style><style>/*</style><style>{classes}</style>{}",
                    doubled("mask", &|i| format!(r#"class="c{i}""#))
                ),
            ),
            (
                "ids with url",
                doubled("mask", &|i| format!(r##"mask="url(#curl{i})""##))
                    .replace(r#"id="m"#, r#"id="curl"#),
            ),
            (
                "same filter again",
                format!(
                    r##"<filter id="f">{}</filter><g filter="{}">{WIDE}</g>"##,
                    OFFSET.repeat(8),
                    "url(#f) ".repeat(300)
                ),
            ),
            (
                "same filter again, and named elsewhere",
                format!(
                    r##"<filter id="f">{}</filter><g filter="{}" data-x="url(#f)">{WIDE}</g>"##,
                    OFFSET.repeat(8),
                    "url(#f) ".repeat(300)
                ),
            ),
            (
                "percents of a large viewport",
                r#"<svg viewBox="0 0 6000000 9"><circle r="50%" stroke="red" stroke-width="1%"/></svg>"#
                    .into(),
            ),
            (
                "depth of what is already counted",
                format!(
                    r##"<defs><g id="x">{0}{1}</g></defs>{0}<use href="#x"/>{1}"##,
                    "<g>".repeat(140),
                    "</g>".repeat(140)
                ),
            ),
            ("spaced filter", images.replace("url(", "url  (")),
            (
                "copies in an unused mask",
                format!(r#"<g id="a0"/>{}"#, {
                    let twice = |i: usize| format!(r##"<use href="#a{i}"/>"##).repeat(2);
                    let copies = (0..22).map(|i| format!(r#"<g id="a{}">{}</g>"#, i + 1, twice(i)));
                    format!("<mask>{}</mask>", copies.collect::<String>())
                }),
            ),
            (
                "arcs",
                format!(
                    r#"<path id="x" d="M0 0a{}"/>{}"#,
                    "9e8 9e8 0 111 0 ".repeat(2700),
                    uses(100)
                ),
            ),
            (
                "filter functions",
                format!(
                    "<style>rect{{filter:{}}}</style>{}",
                    "sepia()".repeat(1000),
                    WIDE.repeat(10)
                ),
            ),
            (
                "fonts",
                format!(r#"<text font-family="{}">a</text>"#, "a,".repeat(7000)),
            ),
            (
                "elements inside others",
                "<style>x g g g g g g g g rect{fill:red}</style>".into(),
            ),
            (
                "depth",
                format!("{}{}", "<g>".repeat(300), "</g>".repeat(300)),
            ),
            ("rules", format!("<style>{}</style>", "a{b:c}".repeat(5000))),
            (
                "viewports",
                r#"<svg width="200%"><circle r="50%"/></svg>"#.into(),
            ),
            (
                "patterns",
                doubled("pattern", &|i| format!(r##"fill="url(#m{i})""##)),
            ),
            (
                "large text",
                r#"<text font-size="1e7" stroke="red" stroke-width="3e7">a</text>"#.into(),
            ),
            ("feImage", images),
            (
                "inherit",
                format!(r##"<g mask="url(#m)"><g mask="inherit">{WIDE}</g></g>"##),
            ),
            (
                "outline",
                format!(r#"<path id="x" d="{long}"/>{}"#, uses(60)),
            ),
            (
                "text",
                format!(r#"<text id="x">{}</text>{}"#, "a".repeat(1000), uses(20)),
            ),
            (
                "copied text",
                format!(
                    r##"<g id="x"><desc>{}</desc></g><text>{}</text>"##,
                    "a".repeat(1000),
                    r##"<tref href="#x"/>"##.repeat(20)
                ),
            ),
            (
                "dashes",
                format!(
                    r#"<g stroke-dasharray="{}">{WIDE}{WIDE}</g>"#,
                    "1 ".repeat(100_000)
                ),
            ),
        ] {
            assert!(expanded(svg48(&body).as_bytes()).is_err(), "{name}");
        }
        let head = r#"<svg xmlns="http://www.w3.org/2000/svg">"#;
        for (name, entities, text) in [
            (
                "entities",
                format!(r#"<!ENTITY a "{}">"#, "x".repeat(60_000)),
                "&a;".repeat(60_000),
            ),
            (
                "nested entities",
                format!(
                    r#"<!ENTITY a "{}"><!ENTITY b '{}'>"#,
                    "x".repeat(60_000),
                    "&a;".repeat(255)
                ),
                "&b;".into(),
            ),
        ] {
            let svg = format!("<!DOCTYPE svg [{entities}]>{head}{text}</svg>");
            assert!(expanded(svg.as_bytes()).is_err(), "{name}");
        }
        // Sizes of the root: percentages are of 100, and nothing is of the size of
        // the icon if it has a `viewBox`.
        let sized = |root: &str| {
            let body = r#"<circle r="40%" stroke="red" stroke-width="10%"/>"#;
            let style = r#"<text style="font-size:100%">a</text>"#;
            let svg =
                format!(r#"<svg xmlns="http://www.w3.org/2000/svg" {root}>{body}{style}</svg>"#);
            expanded(svg.as_bytes()).is_ok()
        };
        assert!(!sized(r#"width="999999999%" height="9""#));
        assert!(sized(r#"width="100%" height="100%""#));
        assert!(sized(r#"width="1em" height="1em" viewBox="0 0 24 24""#));
        assert!(sized(r#"viewBox="0 0 9999 9999""#));
        // usvg goes back to the size of the root without a `viewBox` it can use.
        for unusable in ["", "0 0 0 0", "0 0 24", "0 0 24 -24", "0 0 24 1e-60", "a"] {
            let size = r#"width="6000000" height="6000000""#;
            assert!(
                !sized(&format!(r#"{size} viewBox="{unusable}""#)),
                "{unusable}"
            );
        }
        let size = r#"width="6000000" height="6000000""#;
        assert!(sized(&format!(r#"{size} viewBox="0,0,24,24""#)));
        let inner = r#"<svg viewBox="0 0 900000000 900000000 %"><circle r="50%" stroke="red" stroke-width="1%"/></svg>"#;
        let svg =
            format!(r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">{inner}</svg>"#);
        assert!(expanded(svg.as_bytes()).is_err());
        // A filter counts once, wherever it is written.
        let count = |filter: &str| {
            let body = format!(
                r#"<filter id="f">{}</filter><g {filter}/>"#,
                OFFSET.repeat(8)
            );
            let svg = format!(r#"<svg xmlns="http://www.w3.org/2000/svg">{body}</svg>"#);
            expanded(svg.as_bytes()).unwrap().elements
        };
        assert_eq!(
            count(r##"filter="url(#f)""##),
            count(r##"style="filter:url(#f)""##)
        );
        // Those of Illustrator.
        let svg = r#"<!DOCTYPE svg [<!ENTITY ns_svg "http://www.w3.org/2000/svg">]><svg xmlns="&ns_svg;"/>"#;
        assert_eq!(expanded(svg.as_bytes()).unwrap().elements, 1);
        for (name, body) in [
            (
                "large",
                r#"<g stroke="red" stroke-width="12345"><path d="M0 0H12345678"/></g>"#.into(),
            ),
            (
                "large without a stroke",
                r#"<g stroke="none" stroke-width="123"><circle r="1234567"/></g>"#.into(),
            ),
            (
                "font shorthand",
                r#"<text style="font:1000 12px/2 Neue75 Latin">a</text>"#.into(),
            ),
            (
                "percents",
                r#"<circle r="50%"/><rect rx="20%" ry="2mm"/>"#.into(),
            ),
            (
                "classes",
                format!(
                    "<style>{}.c{{fill:red}}{}</style>",
                    (0..200).map(|i| format!(".c{i},")).collect::<String>(),
                    (0..200)
                        .map(|i| format!(".c{i}{{fill:red}}"))
                        .collect::<String>()
                ),
            ),
            (
                "font",
                format!(
                    "<style>@font-face{{font-family:a;src:url(data:font/woff;base64,{})}}</style>",
                    "a".repeat(100_000)
                ),
            ),
            (
                "attribute of an editor",
                format!(r#"<g xmlns:i="i" i:original-d="{long}" content="{long}"/>"#),
            ),
            (
                "animation",
                format!(
                    r##"<circle id="c"><animate href="#c" attributeName="d" values="{long}"/></circle>"##
                ),
            ),
            (
                "id with inherit",
                r##"<mask id="inherited"/><g mask="url(#inherited)"/>"##.into(),
            ),
            (
                "ids alike",
                r##"<path id="star"/><use id="star 1" href="#star"/><use id="star" href="#star"/>"##
                    .into(),
            ),
            (
                "long style",
                format!(r#"<g style="{}"/>"#, "fill:red;".repeat(1200)),
            ),
        ] {
            assert_eq!(expanded(svg48(&body).as_bytes()).err(), None, "{name}");
        }
        // What real icons do: classes, gradients, a clip path for each shape,
        // and the data of an editor.
        let shape = r##"<rect class="a" fill="url(#g)" clip-path="url(#m)"/>"##;
        let body = format!(
            r##"<style>.a{{filter:url(#f)}} .b{{mask:url(#m9)}} circle{{mask:inherit;filter:url(#f)}}</style><filter id="f">{OFFSET}</filter><linearGradient id="g">{}</linearGradient><clipPath id="m">{WIDE}</clipPath>{}<pgf>{}</pgf>"##,
            "<stop/>".repeat(50),
            shape.repeat(300),
            "a".repeat(200_000)
        );
        let e = expanded(svg48(&body).as_bytes()).unwrap();
        for value in [
            "M1.0000000001-123456789.5.5e8",
            ".5055705512.0029096438",
            "0 00123456789",
            "-1.5e-12,3",
            "1e",
            "",
        ] {
            assert!(whole_digits(value) <= 9, "{value}");
        }
        for value in ["1234567890", "0 01e+9", "1.5E9", "1e99999999999999999999"] {
            assert!(whole_digits(value) > 9, "{value}");
        }
        // The root, the style, the filter, the gradient and its stops, the clip
        // path, the data; then each shape with its clip path, and its filter as a
        // function and as elements.
        assert_eq!(e.elements, 1 + 1 + 2 + 51 + 2 + 1 + 300 * (1 + 2 + 1 + 2));
    }

    /// A raster image that hides the text of an SVG is no way around the largest
    /// size: these formats are not read by [`raster_dimensions`].
    #[test]
    fn disguised_images_are_not_decoded() {
        let mut gif = Vec::new();
        {
            let mut e = gif::Encoder::new(&mut gif, 2, 2, &[0, 0, 0, 255, 0, 0]).unwrap();
            e.write_raw_extension(gif::Extension::Comment.into(), &[b"<svg"])
                .unwrap();
            e.write_frame(&gif::Frame::from_indexed_pixels(2, 2, vec![1; 4], None))
                .unwrap();
        }
        assert!(gif.windows(4).any(|w| w == b"<svg"));
        let svg = svg48(&format!(
            r#"<image width="48" height="48" href="data:image/gif;base64,{}"/>"#,
            base64(&gif)
        ));
        let pix = rasterize(svg.as_bytes(), &usvg::FontdbResolver::system()).unwrap();
        assert!(pix.data().iter().all(|&b| b == 0), "drawn");
    }

    /// An icon that needs too much memory is reported as unreadable, and the
    /// next ones are drawn.
    #[test]
    fn a_heavy_icon_is_refused_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let mut r = renderer();
        r.set_plugin_icons_dir(Some(tmp.path().to_path_buf()));
        let mut draw = |name: &str, body: &str| {
            let path = tmp.path().join(name);
            std::fs::write(&path, svg48(body)).unwrap();
            let a = Appearance {
                icon: Some(path.display().to_string()),
                ..Default::default()
            };
            r.render(&a, tmp.path(), 48).warnings
        };
        // 300 MB if it were drawn: the test must not harm if it fails.
        for (name, tag, attribute, used) in [
            ("masks.svg", "mask", "mask", MASKED),
            ("clips.svg", "clipPath", "clip-path", CLIPPED),
        ] {
            let body = format!("{}{}", chain(tag, attribute, 30), filtered(OFFSET, used));
            let fonts = usvg::FontdbResolver::system();
            let e = rasterize(svg48(&body).as_bytes(), &fonts).map(|_| ());
            assert!(e.is_err_and(|e| e.contains("mémoire")), "{name}");
            let warnings = draw(name, &body);
            assert!(
                warnings.iter().any(|w| w.contains("illisible")),
                "{name}: {warnings:?}"
            );
        }
        assert_eq!(draw("plain.svg", WIDE), Vec::<String>::new());
    }

    /// Markers are refused where a path uses them, not where they are only
    /// defined.
    #[test]
    fn untrusted_svgs_have_no_markers() {
        let svg = |style: &str, path: &str| {
            format!(
                r##"<svg xmlns="http://www.w3.org/2000/svg"><style>{style}</style><marker id="m"><path d="M0 0h9"/></marker><path d="M0 0h9v9" {path}/></svg>"##
            )
        };
        for (style, path) in [
            ("", r##"marker-mid="url(#m)""##),
            ("", r##"style="fill:red;marker:url(#m)""##),
            ("path { marker-end : url(#m) }", ""),
            ("path{/**/marker-end:url(#m)}", ""),
        ] {
            assert!(
                expanded(svg(style, path).as_bytes()).is_err_and(|e| e.contains("marqueurs")),
                "{style} {path}"
            );
        }
        let unused = svg("path{marker:none}", r##"style="marker:none;fill:url(#x)""##);
        assert_eq!(expanded(unused.as_bytes()).unwrap().elements, 5);
    }

    /// A plugin that keeps changing an icon does not fill the memory; the
    /// profile's icons stay loaded.
    #[test]
    fn loaded_plugin_icons_are_bounded() {
        let tmp = tempfile::tempdir().unwrap();
        let (profile, icons) = (tmp.path().join("profil"), tmp.path().join("apps"));
        for d in [&profile, &icons] {
            std::fs::create_dir_all(d).unwrap();
        }
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>"#;
        std::fs::write(profile.join("a.svg"), svg).unwrap();
        let mut r = renderer();
        r.set_plugin_icons_dir(Some(icons.clone()));
        r.icon("a.svg", &profile).unwrap();
        for i in 0..=MAX_UNTRUSTED_ICONS {
            let path = icons.join(format!("etat-{i}.svg"));
            std::fs::write(&path, svg).unwrap();
            r.icon(path.to_str().unwrap(), &profile).unwrap();
            assert!(r.icons.len() <= MAX_UNTRUSTED_ICONS + 1);
        }
        assert_eq!(r.icons.len(), 2);
        assert!(r.icons.contains_key(&(profile.join("a.svg"), true)));
    }

    /// An SVG a plugin sent reads no local file, neither an image nor a named
    /// pipe that would block the render; the same SVG in the profile does.
    #[test]
    fn plugin_icons_read_no_local_file() {
        use std::sync::mpsc::channel;
        use std::time::Duration;
        let tmp = tempfile::tempdir().unwrap();
        let (profile, icons) = (tmp.path().join("profil"), tmp.path().join("apps/demo"));
        for d in [&profile, &icons] {
            std::fs::create_dir_all(d).unwrap();
        }
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(16, 16, image::Rgba([255, 0, 0, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let secret = tmp.path().join("secret.png");
        std::fs::write(&secret, &png).unwrap();
        // A pipe nobody writes to: reading it would block the render.
        let fifo = tmp.path().join("fifo");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let svg = |href: &Path| {
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="10" height="10"><image width="10" height="10" xlink:href="{}"/></svg>"#,
                href.display()
            )
        };
        std::fs::write(icons.join("fichier.svg"), svg(&secret)).unwrap();
        std::fs::write(icons.join("tube.svg"), svg(&fifo)).unwrap();
        std::fs::write(profile.join("local.svg"), svg(&secret)).unwrap();

        let (tx, rx) = channel();
        let (dir, at) = (tmp.path().join("apps"), profile.clone());
        let icons_at = icons.clone();
        std::thread::spawn(move || {
            let mut r = renderer();
            r.set_plugin_icons_dir(Some(dir));
            let mut centre = |icon: String| {
                let a = Appearance {
                    icon: Some(icon),
                    icon_scale: Some(1.0),
                    ..Default::default()
                };
                r.render(&a, &at, 48).image.get_pixel(24, 24).0
            };
            let chosen = centre("local.svg".into());
            let file = centre(icons_at.join("fichier.svg").display().to_string());
            let pipe = centre(icons_at.join("tube.svg").display().to_string());
            let _ = tx.send((chosen, file, pipe));
        });
        let Ok((chosen, file, pipe)) = rx.recv_timeout(Duration::from_secs(10)) else {
            // Unblock the reader before failing, so the test process ends.
            drop(std::fs::OpenOptions::new().write(true).open(&fifo));
            panic!("a plugin icon read the pipe");
        };
        assert_eq!(chosen, [255, 0, 0, 255], "an icon of the profile reads it");
        assert_eq!(file, [0, 0, 0, 255], "a plugin icon does not");
        assert_eq!(pipe, [0, 0, 0, 255]);
    }

    /// SVG markup (from a script, an appearance) with an embedded image that
    /// does not decode reports it, logged once however often it is drawn; a
    /// downloaded SVG with the same image draws without it and without a
    /// word, as the user cannot fix it. Neither reads local files.
    #[test]
    fn broken_images_embedded_in_markup_are_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let (profile, cache) = (tmp.path().join("profil"), tmp.path().join("cache"));
        for d in [&profile, &cache] {
            std::fs::create_dir_all(d).unwrap();
        }
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(16, 16, image::Rgba([0, 0, 255, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let svg = |data: &[u8]| {
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="10" height="10"><image width="10" height="10" xlink:href="data:image/png;base64,{}"/></svg>"#,
                base64(data)
            )
        };
        let (whole, cut) = (svg(&png), svg(&png[..png.len() * 2 / 3]));
        std::fs::write(cache.join("site.svg"), &cut).unwrap();
        let mut r = renderer();
        r.set_downloads_dir(Some(cache.clone()));
        let mut draw = |icon: String| {
            let a = Appearance {
                icon: Some(icon),
                icon_scale: Some(1.0),
                ..Default::default()
            };
            let out = r.render(&a, &profile, 48);
            assert!(out.warnings.is_empty(), "{:?}", out.warnings);
            (out.resource_warnings, out.image.get_pixel(24, 24).0)
        };
        assert_eq!(draw(whole.clone()), (Vec::new(), [0, 0, 255, 255]));
        for _ in 0..2 {
            let (w, centre) = draw(cut.clone());
            assert!(w.len() == 1 && w[0].contains("image/png"), "{w:?}");
            assert_eq!(centre, [0, 0, 0, 255], "drawn without the image");
        }
        let (w, centre) = draw(cache.join("site.svg").display().to_string());
        assert_eq!((w, centre), (Vec::new(), [0, 0, 0, 255]));
        assert_eq!(r.inline.len(), 2, "each markup loaded once");
    }

    /// An embedded image whose `data:` text does not decode (Base64 cut
    /// short, a stray character, no comma) is dropped by usvg before any
    /// resolver sees it: it is reported all the same, in markup, in a local
    /// SVG and in an SVG embedded in either, but not in a downloaded SVG.
    #[test]
    fn undecodable_data_urls_are_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let (profile, cache) = (tmp.path().join("profil"), tmp.path().join("cache"));
        for d in [&profile, &cache] {
            std::fs::create_dir_all(d).unwrap();
        }
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(16, 16, image::Rgba([0, 0, 255, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let text = base64(&png);
        // One character past a whole group: no Base64 decoder accepts it.
        let cut = &text[..text.len() / 4 * 4 - 3];
        let svg = |href: &str| {
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="10" height="10"><image width="10" height="10" xlink:href="{href}"/></svg>"#
            )
        };
        let broken = [
            format!("data:image/png;base64,{cut}"),
            format!("data:image/png;base64,{}!", &text[..8]),
            "data:image/png;base64".to_string(),
        ];
        let nested = format!(
            "data:image/svg+xml;base64,{}",
            base64(svg(&broken[0]).as_bytes())
        );
        let mut r = renderer();
        r.set_downloads_dir(Some(cache.clone()));
        let mut draw = |icon: String| {
            let a = Appearance {
                icon: Some(icon),
                ..Default::default()
            };
            let out = r.render(&a, &profile, 48);
            assert!(out.warnings.is_empty(), "{:?}", out.warnings);
            out.resource_warnings
        };
        let whole = format!("data:image/png;base64,{text}");
        assert_eq!(draw(svg(&whole)), Vec::<String>::new());
        for (i, href) in broken.iter().chain([&nested]).enumerate() {
            let w = draw(svg(href));
            assert!(
                w.len() == 1 && w[0].contains("image intégrée"),
                "markup {i}: {w:?}"
            );
            let name = format!("icone-{i}.svg");
            std::fs::write(profile.join(&name), svg(href)).unwrap();
            let w = draw(name.clone());
            assert!(
                w.len() == 1 && w[0].contains(&name) && w[0].contains("image intégrée"),
                "file {i}: {w:?}"
            );
            let site = cache.join(&name);
            std::fs::write(&site, svg(href)).unwrap();
            assert_eq!(draw(site.display().to_string()), Vec::<String>::new());
        }
        assert!(draw(svg(&broken[0]))[0].contains("image/png"));
    }

    /// usvg also draws an `<svg>` without the SVG namespace: its embedded
    /// images whose `data:` text does not decode are reported as well, in an
    /// `image`, a `feImage` or a nested `svg`, in markup, a local SVG and a
    /// local SVGZ.
    #[test]
    fn undecodable_data_urls_without_a_namespace_are_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(16, 16, image::Rgba([0, 0, 255, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let text = base64(&png);
        let cut = &text[..text.len() / 4 * 4 - 3];
        let documents = |href: &str| {
            [
                format!(
                    r#"<svg width="10" height="10"><image width="10" height="10" href="{href}"/></svg>"#
                ),
                format!(
                    r#"<svg width="10" height="10"><filter id="f"><feImage href="{href}"/></filter><rect width="10" height="10" filter="url(#f)"/></svg>"#
                ),
                format!(
                    r#"<svg width="10" height="10"><svg width="10" height="10"><image width="10" height="10" href="{href}"/></svg></svg>"#
                ),
            ]
        };
        let mut r = renderer();
        let mut draw = |icon: String| {
            let a = Appearance {
                icon: Some(icon),
                ..Default::default()
            };
            let out = r.render(&a, tmp.path(), 48);
            assert!(out.warnings.is_empty(), "{:?}", out.warnings);
            out.resource_warnings
        };
        for svg in documents(&format!("data:image/png;base64,{text}")) {
            assert_eq!(draw(svg), Vec::<String>::new());
        }
        for (i, svg) in documents(&format!("data:image/png;base64,{cut}"))
            .into_iter()
            .enumerate()
        {
            let w = draw(svg.clone());
            assert!(w.len() == 1 && w[0].contains("Base64"), "markup {i}: {w:?}");
            let name = format!("icone-{i}.svg");
            std::fs::write(tmp.path().join(&name), &svg).unwrap();
            let w = draw(name.clone());
            assert!(
                w.len() == 1 && w[0].contains(&name) && w[0].contains("Base64"),
                "file {i}: {w:?}"
            );
            let name = format!("icone-{i}.svgz");
            std::fs::write(tmp.path().join(&name), gzip(svg.as_bytes())).unwrap();
            let w = draw(name.clone());
            assert!(
                w.len() == 1 && w[0].contains(&name) && w[0].contains("Base64"),
                "svgz {i}: {w:?}"
            );
        }
    }

    /// `data` in a gzip stream of stored (uncompressed) deflate blocks.
    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
        let mut blocks = data.chunks(0xffff).peekable();
        if blocks.peek().is_none() {
            out.extend([1, 0, 0, 0xff, 0xff]);
        }
        while let Some(block) = blocks.next() {
            let len = block.len() as u16;
            out.push(u8::from(blocks.peek().is_none()));
            out.extend(len.to_le_bytes());
            out.extend((!len).to_le_bytes());
            out.extend(block);
        }
        let mut crc = !0u32;
        for b in data {
            crc ^= *b as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    crc >> 1 ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        out.extend((!crc).to_le_bytes());
        out.extend((data.len() as u32).to_le_bytes());
        out
    }

    fn base64(data: &[u8]) -> String {
        const ABC: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in data.chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    #[test]
    fn missing_icon_is_reported_and_marked() {
        let a = Appearance {
            icon: Some("nope/missing.svg".into()),
            ..Default::default()
        };
        let r = renderer().render(&a, Path::new("."), 96);
        assert_eq!(r.warnings.len(), 1);
        let px = r.image.get_pixel(88, 12).0;
        assert!(px[0] > 150 && px[1] < 100, "red mark, got {px:?}");
    }

    #[test]
    fn text_draws_something_white() {
        let a = Appearance {
            text: Some("Hello\nworld".into()),
            text_position: Some(TextPosition::Center),
            ..Default::default()
        };
        let r = renderer().render(&a, Path::new("."), 96);
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
        let bright = r
            .image
            .pixels()
            .filter(|p| p.0[0] > 200 && p.0[3] == 255)
            .count();
        assert!(
            bright > 50,
            "only {bright} bright pixels: are system fonts available?"
        );
    }
}
