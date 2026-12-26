//! Renders the image of a key from its [`Appearance`].
//!
//! Keys are drawn at `SUPERSAMPLE` times their final size, then scaled down, which is
//! what Automation did (288 px for 96 px keys). The result keeps an alpha channel
//! (transparent outside the rounded corners): the device composes it onto black, an
//! editor onto its own background.

pub mod color;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use deckoder_model::{Appearance, Color, RenderOptions, TextPosition};
use image::RgbaImage;
use resvg::tiny_skia::{self, Mask, MaskType, Pixmap, PixmapPaint, Transform};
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

/// Whether a value (`marker-end`, `style`) or a style sheet puts markers on
/// paths. Merely defining some, as Inkscape does, is no use of them.
fn uses_markers(css: &str) -> bool {
    css.split([';', '{', '}']).any(|declaration| {
        declaration
            .split_once("marker")
            .is_some_and(|(_, value)| value.contains("url("))
    })
}

/// Steps (`feOffset`…) of a filter in an untrusted SVG, real icons having 5 at
/// most: resvg keeps an image of several times the icon for each.
const MAX_FILTER_STEPS: usize = 8;

/// Elements of an SVG document once each `<use>` is replaced by what it
/// repeats, as usvg does; `None` past [`MAX_UNTRUSTED_ELEMENTS`], if some
/// repeat themselves, if paths have markers, which usvg repeats at each of
/// their points, or if a filter has more than [`MAX_FILTER_STEPS`]. A document that does not parse has none: usvg refuses it.
fn expanded_elements(svg: &[u8]) -> Option<usize> {
    use usvg::roxmltree::{Document, Node, NodeId, ParsingOptions};

    /// usvg goes no deeper.
    const MAX_DEPTH: usize = 1024;

    struct Count<'a, 'i> {
        by_id: HashMap<&'a str, Node<'a, 'i>>,
        /// `None` while an element is being counted.
        known: HashMap<NodeId, Option<usize>>,
    }

    impl<'a, 'i> Count<'a, 'i> {
        fn of(&mut self, node: Node<'a, 'i>, depth: usize) -> Option<usize> {
            if depth > MAX_DEPTH {
                return None;
            }
            if let Some(known) = self.known.get(&node.id()) {
                return *known;
            }
            self.known.insert(node.id(), None);
            // `href` and `xlink:href` both, whichever usvg follows.
            let targets: Vec<_> = node
                .attributes()
                .filter(|a| a.name() == "href" && node.tag_name().name() == "use")
                .filter_map(|a| a.value().trim().strip_prefix('#'))
                .filter_map(|id| self.by_id.get(id).copied())
                .collect();
            let mut total = 1;
            for n in node.children().filter(Node::is_element).chain(targets) {
                total += self.of(n, depth + 1)?;
                if total > MAX_UNTRUSTED_ELEMENTS {
                    return None;
                }
            }
            self.known.insert(node.id(), Some(total));
            Some(total)
        }
    }

    let options = ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let Some(doc) = std::str::from_utf8(svg)
        .ok()
        .and_then(|text| Document::parse_with_options(text, options).ok())
    else {
        return Some(0);
    };
    let mut by_id = HashMap::new();
    for node in doc.descendants() {
        let marked = node.attributes().any(|a| match a.name() {
            "style" => uses_markers(a.value()),
            name => name.starts_with("marker") && a.value().contains("url("),
        });
        let sheet = node.tag_name().name() == "style"
            && node
                .descendants()
                .any(|n| n.is_text() && n.text().is_some_and(uses_markers));
        let steps = node.children().filter(|n| n.is_element()).count();
        let long_filter = node.tag_name().name() == "filter" && steps > MAX_FILTER_STEPS;
        if marked || sheet || long_filter {
            return None;
        }
        if let Some(id) = node.attribute("id") {
            // The first one, as usvg.
            by_id.entry(id).or_insert(node);
        }
    }
    let mut count = Count {
        by_id,
        known: HashMap::new(),
    };
    count.of(doc.root_element(), 0)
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
    let (images, elements) = (
        AtomicUsize::new(MAX_UNTRUSTED_IMAGES),
        AtomicUsize::new(MAX_UNTRUSTED_ELEMENTS),
    );
    let spend = |left: &AtomicUsize, n: usize| {
        left.try_update(Ordering::Relaxed, Ordering::Relaxed, |l| l.checked_sub(n))
            .is_ok()
    };
    let spend_elements = |svg: &[u8]| expanded_elements(svg).is_some_and(|n| spend(&elements, n));
    if untrusted {
        if is_gzip(data) {
            return Err("SVG compressé refusé".into());
        }
        if !spend_elements(data) {
            return Err(format!(
                "SVG refusé : plus de {MAX_UNTRUSTED_ELEMENTS} éléments à dessiner, des marqueurs ou un filtre de plus de {MAX_FILTER_STEPS} étapes"
            ));
        }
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
                !is_gzip(&data) && data.windows(4).any(|w| w == b"<svg") && spend_elements(&data)
            }
        };
        // usvg asks for an image again at each `<use>` of it.
        if untrusted && !(spend(&images, 1) && accepted()) {
            return None;
        }
        let image = by_data(mime, data.clone(), opt, r).filter(decodes);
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

/// Filters inside one another in an untrusted SVG: each holds an image of
/// several times the icon (up to 10 MB) while those inside it are drawn, and
/// one more for each of its steps ([`MAX_FILTER_STEPS`]).
const MAX_NESTED_FILTERS: usize = 4;
/// How much skewed groups may stretch the image of a filter, in each direction.
const MAX_FILTER_STRETCH: f32 = 4.0;

/// Looks for what makes resvg allocate images far larger than the icon: a
/// failed allocation would abort the daemon. The images of the groups, masks
/// and clip paths are no larger than the one they are drawn on.
#[derive(Clone, Copy)]
struct Memory {
    /// From the current group to the image it is drawn on.
    transform: Transform,
    filters: usize,
    stretch: f32,
}

impl Memory {
    /// Why `group` is refused, for itself or for what it contains: its masks,
    /// its texts and the SVG images it embeds too.
    fn refusal(mut self, group: &usvg::Group) -> Option<&'static str> {
        self.transform = self.transform.pre_concat(group.transform());
        if !group.filters().is_empty() {
            // As resvg does: a filter applies in the group's own axes, scaled,
            // and the image's bounds are converted to these axes. They grow
            // without limit as a skew brings the axes together.
            let t = self.transform;
            let (sx, sy) = (t.sx.hypot(t.ky), t.kx.hypot(t.sy));
            let axes = Transform::from_row(t.sx / sx, t.ky / sx, t.kx / sy, t.sy / sy, 0.0, 0.0);
            // resvg does not draw the group either.
            let inverse = axes.invert()?;
            self.transform = inverse.pre_concat(t);
            self.filters += 1;
            self.stretch *= (inverse.sx.abs() + inverse.kx.abs())
                .max(inverse.ky.abs() + inverse.sy.abs())
                .max(1.0);
            if self.filters > MAX_NESTED_FILTERS {
                return Some("trop de filtres imbriqués");
            }
            if self.stretch.is_nan() || self.stretch > MAX_FILTER_STRETCH {
                return Some("filtre trop incliné");
            }
        }
        // `Node::subroots` stops at the mask of a mask.
        let mut mask = group.mask();
        while let Some(m) = mask {
            if let Some(why) = self.refusal(m.root()) {
                return Some(why);
            }
            mask = m.mask();
        }
        let mut clip = group.clip_path();
        while let Some(c) = clip {
            if let Some(why) = self.refusal(c.root()) {
                return Some(why);
            }
            clip = c.clip_path();
        }
        group.children().iter().find_map(|node| {
            let mut why = match node {
                usvg::Node::Group(g) => self.refusal(g),
                usvg::Node::Path(p) => {
                    let paints = [p.fill().map(|f| f.paint()), p.stroke().map(|s| s.paint())];
                    // A pattern's tile is drawn whole, whatever its size.
                    paints
                        .iter()
                        .any(|p| matches!(p, Some(usvg::Paint::Pattern(_))))
                        .then_some("motif de remplissage (pattern)")
                }
                usvg::Node::Image(_) | usvg::Node::Text(_) => None,
            };
            node.subroots(|g| {
                if why.is_none() {
                    why = self.refusal(g);
                }
            });
            why
        })
    }
}

/// An SVG that the user did not choose, drawn at [`UNTRUSTED_SVG_SIDE`].
fn rasterize(svg: &[u8], fonts: &usvg::FontdbResolver) -> Result<Pixmap, String> {
    let (tree, _) = svg_tree(svg, Resources::Downloaded, fonts)?;
    let memory = Memory {
        transform: Transform::identity(),
        filters: 0,
        stretch: 1.0,
    };
    if let Some(why) = memory.refusal(tree.root()) {
        return Err(format!("SVG refusé : {why}"));
    }
    let (w, h) = (tree.size().width(), tree.size().height());
    let k = UNTRUSTED_SVG_SIDE / w.max(h);
    let side = |l: f32| (l * k).round().max(1.0) as u32;
    let mut pix = Pixmap::new(side(w), side(h)).ok_or("image vide")?;
    resvg::render(&tree, Transform::from_scale(k, k), &mut pix.as_mut());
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
        assert_eq!(expanded_elements(nested(6).as_bytes()), None);
        let cycle = r##"<svg><g id="a"><use href="#b"/></g><g id="b"><use href="#a"/></g></svg>"##;
        assert_eq!(expanded_elements(cycle.as_bytes()), None);
        let deep = "<g>".repeat(5000) + &"</g>".repeat(5000);
        assert_eq!(expanded_elements(deep.as_bytes()), None);
    }

    /// For the texts of test SVGs: without a family, usvg wants Times New Roman,
    /// which not every machine has.
    const FONT: &str = r#"font-family="'DejaVu Sans', sans-serif""#;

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
            (
                "embedded",
                format!(
                    r#"<image width="48" height="48" href="data:image/svg+xml;base64,{}"/>"#,
                    base64(svg(&painted).as_bytes())
                ),
            ),
        ] {
            let e = draw(&svg(&body)).expect_err(name);
            assert!(e.contains("motif"), "{name}: {e}");
        }
        // usvg drops a text for which it finds no font, and its pattern too.
        let text = |fill: &str| svg(&format!(r#"<text y="40" {FONT} fill="{fill}">a</text>"#));
        let plain = rasterize(text("red").as_bytes(), &fonts).unwrap();
        if plain.data().iter().any(|&b| b != 0) {
            let e = draw(&text("url(#p)")).expect_err("text");
            assert!(e.contains("motif"), "text: {e}");
        }
    }

    /// Filters keep working, but not where resvg would need images far larger
    /// than the icon: terabytes for the skew here, gigabytes for the nesting.
    #[test]
    fn untrusted_svgs_have_bounded_filters() {
        let fonts = usvg::FontdbResolver::system();
        let draw = |body: &str| {
            let svg = format!(
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="48" height="48"><filter id="f"><feGaussianBlur stdDeviation="1"/></filter>{body}</svg>"##
            );
            rasterize(svg.as_bytes(), &fonts).map(|_| ())
        };
        let rect = r#"<rect width="9000" height="9000" fill="red"/>"#;
        let nested = |n: usize, attributes: &str| {
            let group = format!(r##"<g filter="url(#f)" {attributes}>{rect}"##);
            format!("{}{}", group.repeat(n), "</g>".repeat(n))
        };
        assert_eq!(draw(&nested(1, "")), Ok(()));
        assert_eq!(draw(&nested(MAX_NESTED_FILTERS, "")), Ok(()));
        assert_eq!(draw(&nested(1, r#"transform="rotate(30)""#)), Ok(()));
        assert_eq!(draw(&nested(1, r#"transform="skewX(30)""#)), Ok(()));
        for (name, body, why) in [
            ("nested", nested(500, ""), "imbriqués"),
            (
                "steps",
                format!(
                    r##"<filter id="s">{}</filter><g filter="url(#s)">{rect}</g>"##,
                    r#"<feOffset in="SourceGraphic" dx="1"/>"#.repeat(600)
                ),
                "8 étapes",
            ),
            (
                "skewed",
                nested(1, r#"transform="skewX(89.99)""#),
                "incliné",
            ),
            (
                "skewed little by little",
                nested(3, r#"transform="skewX(50)""#),
                "incliné",
            ),
            (
                "skewed around",
                format!(r#"<g transform="skewX(89.99)">{}</g>"#, nested(1, "")),
                "incliné",
            ),
        ] {
            let e = draw(&body).expect_err(name);
            assert!(e.contains(why), "{name}: {e}");
        }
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
            assert_eq!(
                expanded_elements(svg(style, path).as_bytes()),
                None,
                "{style} {path}"
            );
        }
        let unused = svg("path{marker:none}", r##"style="marker:none;fill:url(#x)""##);
        assert_eq!(expanded_elements(unused.as_bytes()), Some(5));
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
