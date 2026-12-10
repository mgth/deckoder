//! Icons of web sites, for keys that open a page and have no icon of their own.
//!
//! The icon of a site is looked for in its home page (`<link rel="icon">`,
//! `apple-touch-icon`), then at `/favicon.ico`: the key's own address is never
//! fetched, it may do something. It is kept in a cache folder,
//! one file per site, SVG as it came and other images converted to PNG, and
//! downloaded again only when asked.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use deckoder_model::is_web_url;
use ureq::http::Uri;

use crate::net::{MAX_BODY, SendError, send};

/// Time allowed for each download.
const TIMEOUT: Duration = Duration::from_secs(10);
/// Icons declared by the page tried, best first, before `/favicon.ico`.
const MAX_CANDIDATES: usize = 5;

/// `$XDG_CACHE_HOME/deckoder/favicons`, or `~/.cache/deckoder/favicons`.
pub fn cache_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(base.join("deckoder").join("favicons"))
}

/// The site of a web address, as a file name: `www.example.org`, `localhost_8080`.
pub fn site(url: &str) -> Option<String> {
    if !is_web_url(url) {
        return None;
    }
    let uri: Uri = url.trim().parse().ok()?;
    let host = uri.host()?.to_ascii_lowercase();
    let mut name: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if name.is_empty() {
        return None;
    }
    if name.starts_with('.') {
        name.insert(0, '_');
    }
    if let Some(port) = uri.port_u16() {
        name = format!("{name}_{port}");
    }
    Some(name)
}

/// Where a site's icon is, once downloaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FaviconStatus {
    /// Not a web page, or icons are not looked for.
    None,
    Fetching,
    Ready(PathBuf),
    /// The last download failed; an older icon may still be used.
    Failed(String),
}

/// The icons of the sites keys open, downloaded in the background.
pub struct Favicons {
    dir: Option<PathBuf>,
    sites: RefCell<HashMap<String, FaviconStatus>>,
    tx: Sender<(String, Result<PathBuf, String>)>,
    rx: Receiver<(String, Result<PathBuf, String>)>,
    requested: RefCell<Vec<String>>,
}

impl Default for Favicons {
    /// Looks for no icon.
    fn default() -> Self {
        Self::new(None)
    }
}

impl Favicons {
    /// Icons kept in `dir`; `None` looks for no icon.
    /// Where the icons are stored, if anywhere.
    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    pub fn new(dir: Option<PathBuf>) -> Self {
        let (tx, rx) = channel();
        Self {
            dir,
            sites: RefCell::default(),
            tx,
            rx,
            requested: RefCell::default(),
        }
    }

    /// State of the icon of `url`'s site; starts downloading it the first time
    /// it is not in the cache.
    pub fn status(&self, url: &str) -> FaviconStatus {
        let (Some(dir), Some(site)) = (&self.dir, site(url)) else {
            return FaviconStatus::None;
        };
        let mut sites = self.sites.borrow_mut();
        if let Some(s) = sites.get(&site) {
            return s.clone();
        }
        let s = match cached(dir, &site) {
            Some(p) => FaviconStatus::Ready(p),
            None => {
                self.spawn(dir, &site, url);
                FaviconStatus::Fetching
            }
        };
        sites.insert(site, s.clone());
        s
    }

    /// The icon file of `url`'s site, if there is one yet.
    pub fn icon(&self, url: &str) -> Option<PathBuf> {
        match self.status(url) {
            FaviconStatus::Ready(p) => Some(p),
            FaviconStatus::None => None,
            // The previous icon, while a new one is downloaded or if that failed.
            _ => cached(self.dir.as_ref()?, &site(url)?),
        }
    }

    /// Downloads the icon of `url`'s site again.
    pub fn refresh(&self, url: &str) {
        let (Some(dir), Some(site)) = (&self.dir, site(url)) else {
            return;
        };
        let mut sites = self.sites.borrow_mut();
        if sites.get(&site) == Some(&FaviconStatus::Fetching) {
            return;
        }
        self.spawn(dir, &site, url);
        sites.insert(site, FaviconStatus::Fetching);
        self.requested.borrow_mut().push(url.to_owned());
    }

    /// The addresses [`Favicons::refresh`] was called for since the last call.
    pub fn take_requested(&self) -> Vec<String> {
        std::mem::take(&mut self.requested.borrow_mut())
    }

    /// Takes the finished downloads; true if an icon changed.
    pub fn poll(&self) -> bool {
        let mut any = false;
        while let Ok((site, result)) = self.rx.try_recv() {
            let status = match result {
                Ok(p) => {
                    tracing::info!("icône du site {site} : {}", p.display());
                    FaviconStatus::Ready(p)
                }
                Err(e) => {
                    tracing::warn!("icône du site {site} : {e}");
                    FaviconStatus::Failed(e)
                }
            };
            self.sites.borrow_mut().insert(site, status);
            any = true;
        }
        any
    }

    /// Whether downloads are under way.
    pub fn busy(&self) -> bool {
        self.sites
            .borrow()
            .values()
            .any(|s| *s == FaviconStatus::Fetching)
    }

    fn spawn(&self, dir: &Path, site: &str, url: &str) {
        let (tx, dir, site, url) = (
            self.tx.clone(),
            dir.to_owned(),
            site.to_owned(),
            url.trim().to_owned(),
        );
        std::thread::spawn(move || {
            let r = fetch(&url, &dir, &site);
            let _ = tx.send((site, r));
        });
    }
}

/// The icon file of `site` in `dir`.
fn cached(dir: &Path, site: &str) -> Option<PathBuf> {
    ["svg", "png"]
        .map(|ext| dir.join(format!("{site}.{ext}")))
        .into_iter()
        .find(|p| p.is_file())
}

/// Downloads the icon of `url`'s site into `dir`.
pub fn fetch(url: &str, dir: &Path, site: &str) -> Result<PathBuf, String> {
    let start: Uri = url
        .trim()
        .parse()
        .map_err(|e| format!("adresse invalide : {e}"))?;
    // The site's home page, not the key's address: that one may be a
    // single-use link or a command.
    let home = match (start.scheme_str(), start.authority()) {
        (Some(scheme), Some(authority)) => format!("{scheme}://{authority}/"),
        _ => return Err(format!("adresse invalide : {url}")),
    };
    // The address reached is kept even when the page itself is refused or
    // unreadable, or when that address does not answer: an http home moved to
    // https gets its icons over https.
    let (reached, page, mut last) = match get(&home, "text/html,application/xhtml+xml") {
        Ok((uri, Ok(body))) => (
            Some(uri),
            Some(String::from_utf8_lossy(&body).into_owned()),
            None,
        ),
        Ok((uri, Err(e))) => (Some(uri), None, Some(format!("page : {e}"))),
        Err(e) => (None, None, Some(format!("page : {e}"))),
    };
    let home: Uri = home
        .parse()
        .map_err(|e| format!("adresse invalide : {e}"))?;
    for c in candidates(&home, reached.as_ref(), page.as_deref()) {
        match get(&c, "image/svg+xml,image/png,image/*;q=0.8")
            .and_then(|(_, body)| body)
            .and_then(|b| store(dir, site, &b))
        {
            Ok(p) => return Ok(p),
            Err(e) => last = Some(format!("{c} : {e}")),
        }
    }
    Err(last.unwrap_or_else(|| "aucune icône".into()))
}

/// The icons to try for the site at `home`, given the address its home page
/// reached after redirects and that page's HTML, when it answered: at most
/// [`MAX_CANDIDATES`] the page declares, then `/favicon.ico` of the address
/// reached. A site reached over https, asked for or after a redirect, never
/// gets its icon over http.
fn candidates(home: &Uri, reached: Option<&Uri>, html: Option<&str>) -> Vec<String> {
    let secure = |u: &str| {
        u.get(..8)
            .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
    };
    let base = reached.unwrap_or(home);
    let https = [home, base].iter().any(|u| {
        u.scheme_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("https"))
    });
    let mut out: Vec<String> = Vec::new();
    if let Some(html) = html {
        for c in icon_links(html).iter().filter_map(|h| join(base, h)) {
            if out.len() == MAX_CANDIDATES {
                break;
            }
            if (!https || secure(&c)) && !out.contains(&c) {
                out.push(c);
            }
        }
    }
    if let Some(ico) = join(base, "/favicon.ico")
        && (!https || secure(&ico))
        && !out.contains(&ico)
    {
        out.push(ico);
    }
    out
}

/// An address reached after redirects, and its body or why there is none.
type Answer = (Uri, Result<Vec<u8>, String>);

/// GET `url`: the address reached after redirects, and the body or why there
/// is none (an HTTP error, a body that cannot be read, an address of the chain
/// that did not answer or whose redirect was refused: an https one keeps the
/// site on https). Fails only when no address was asked.
fn get(url: &str, accept: &str) -> Result<Answer, String> {
    let headers = [("Accept".to_owned(), accept.to_owned())];
    let (uri, mut resp) = match send("GET", url, &headers, None, TIMEOUT) {
        Ok(r) => r,
        Err(SendError {
            at: Some(at),
            message,
        }) => return Ok((at, Err(message))),
        Err(SendError { at: None, message }) => return Err(message),
    };
    if !resp.status().is_success() {
        return Ok((uri, Err(format!("HTTP {}", resp.status().as_u16()))));
    }
    let body = resp
        .body_mut()
        .with_config()
        .limit(MAX_BODY)
        .read_to_vec()
        .map_err(|e| e.to_string());
    Ok((uri, body))
}

/// Writes an icon as `site.svg`, or `site.png` for any other image, replacing
/// the previous one.
fn store(dir: &Path, site: &str, data: &[u8]) -> Result<PathBuf, String> {
    let (ext, bytes) = if looks_like_svg(data) {
        ("svg", data.to_vec())
    } else {
        let img = image::load_from_memory(data).map_err(|e| format!("image illisible : {e}"))?;
        let mut png = Vec::new();
        img.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .map_err(|e| e.to_string())?;
        ("png", png)
    };
    std::fs::create_dir_all(dir).map_err(|e| format!("{} : {e}", dir.display()))?;
    let path = dir.join(format!("{site}.{ext}"));
    // A unique temporary file: the daemon and the editor may store the same icon.
    deckoder_model::write_atomic(&path, &bytes).map_err(|e| format!("{} : {e}", path.display()))?;
    let other = dir.join(format!(
        "{site}.{}",
        if ext == "svg" { "png" } else { "svg" }
    ));
    let _ = std::fs::remove_file(other);
    Ok(path)
}

fn looks_like_svg(data: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&data[..data.len().min(1024)]).to_ascii_lowercase();
    let head = head.trim_start_matches('\u{feff}').trim_start();
    (head.starts_with("<svg") || head.starts_with("<?xml") || head.starts_with("<!--"))
        && head.contains("<svg")
}

/// Icon addresses declared by a page, best first: SVG, then the largest.
fn icon_links(html: &str) -> Vec<String> {
    // ASCII lowercasing keeps byte offsets, so positions match `html`.
    let lower = html.to_ascii_lowercase();
    let mut found: Vec<(u32, String)> = Vec::new();
    let mut from = 0;
    while let Some(i) = lower[from..].find("<link") {
        let start = from + i + "<link".len();
        let Some(len) = lower[start..].find('>') else {
            break;
        };
        let end = start + len;
        from = end;
        let attrs = attributes(&html[start..end]);
        let get = |name: &str| {
            attrs
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        };
        let rel = get("rel").unwrap_or_default().to_ascii_lowercase();
        let rels: Vec<&str> = rel.split_whitespace().collect();
        let apple = rels
            .iter()
            .any(|r| matches!(*r, "apple-touch-icon" | "apple-touch-icon-precomposed"));
        if !apple && !rels.contains(&"icon") {
            continue;
        }
        let Some(href) = get("href").map(str::trim).filter(|h| !h.is_empty()) else {
            continue;
        };
        if href.to_ascii_lowercase().starts_with("data:") {
            continue;
        }
        let path = href.split(['?', '#']).next().unwrap_or_default();
        let svg = get("type").is_some_and(|t| t.eq_ignore_ascii_case("image/svg+xml"))
            || path.to_ascii_lowercase().ends_with(".svg");
        let size = get("sizes")
            .unwrap_or_default()
            .split_whitespace()
            .filter_map(|s| {
                if s.eq_ignore_ascii_case("any") {
                    return Some(1000);
                }
                s.split(['x', 'X']).next()?.parse::<u32>().ok()
            })
            .max()
            .unwrap_or(if apple { 180 } else { 32 });
        let score = if svg { u32::MAX } else { size };
        found.push((score, href.to_owned()));
    }
    // Stable: equal scores keep the page's order.
    found.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    found.into_iter().map(|(_, h)| h).collect()
}

/// Attributes of a tag, names in lowercase, `&amp;` decoded in values.
fn attributes(tag: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = tag;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '/');
        if rest.is_empty() {
            break;
        }
        let name_len = rest
            .find(|c: char| c.is_whitespace() || c == '=' || c == '/')
            .unwrap_or(rest.len());
        let name = rest[..name_len].to_ascii_lowercase();
        rest = rest[name_len..].trim_start();
        let mut value = String::new();
        if let Some(r) = rest.strip_prefix('=') {
            let r = r.trim_start();
            let (v, after) = match r.chars().next() {
                Some(q @ ('"' | '\'')) => match r[1..].find(q) {
                    Some(e) => (&r[1..1 + e], &r[2 + e..]),
                    None => (&r[1..], ""),
                },
                _ => {
                    let e = r.find(char::is_whitespace).unwrap_or(r.len());
                    (&r[..e], &r[e..])
                }
            };
            value = v.replace("&amp;", "&");
            rest = after;
        }
        if name.is_empty() {
            // A stray character: skip it.
            let mut chars = rest.chars();
            chars.next();
            rest = chars.as_str();
            continue;
        }
        out.push((name, value));
    }
    out
}

/// `href` made absolute against the page at `base`, as RFC 3986 (section 5.2)
/// resolves references: only `.` and `..` segments are removed, so empty
/// segments stay, and a lone query keeps the page's path. Only web addresses;
/// the fragment, never sent, is dropped.
pub(crate) fn join(base: &Uri, href: &str) -> Option<String> {
    let href = href.trim();
    let href = href.split_once('#').map_or(href, |(h, _)| h);
    if is_web_url(href) {
        return Some(without_dot_segments(href));
    }
    let scheme = base.scheme_str()?;
    if let Some(rest) = href.strip_prefix("//") {
        let url = format!("{scheme}://{rest}");
        return is_web_url(&url).then(|| without_dot_segments(&url));
    }
    if href
        .split(['/', '?'])
        .next()
        .is_some_and(|first| first.contains(':'))
    {
        // Another scheme: `javascript:`, `data:`…
        return None;
    }
    let authority = base.authority()?;
    let (path, query) = match href.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (href, None),
    };
    let (path, query) = if path.is_empty() {
        (base.path().to_owned(), query.or(base.query()))
    } else if path.starts_with('/') {
        (remove_dot_segments(path), query)
    } else {
        // Merged with the page's directory.
        let page = base.path();
        let dir = &page[..page.rfind('/').map_or(0, |i| i + 1)];
        let dir = if dir.is_empty() { "/" } else { dir };
        (remove_dot_segments(&format!("{dir}{path}")), query)
    };
    let query = query.map(|q| format!("?{q}")).unwrap_or_default();
    Some(format!("{scheme}://{authority}{path}{query}"))
}

/// An absolute address (`scheme://authority/path?query`, no fragment) with
/// the `.` and `..` segments of its path removed, as RFC 3986 (section 5.2.2)
/// does for references that carry an authority; the query and empty segments
/// stay as they are.
fn without_dot_segments(url: &str) -> String {
    let Some(start) = url.find("://").map(|i| i + 3) else {
        return url.to_owned();
    };
    let path_start = url[start..]
        .find(['/', '?'])
        .map_or(url.len(), |i| start + i);
    let path_end = url[path_start..]
        .find('?')
        .map_or(url.len(), |i| path_start + i);
    let path = &url[path_start..path_end];
    if path.is_empty() {
        return url.to_owned();
    }
    format!(
        "{}{}{}",
        &url[..path_start],
        remove_dot_segments(path),
        &url[path_end..]
    )
}

/// RFC 3986, section 5.2.4: `path` without its `.` and `..` segments.
fn remove_dot_segments(path: &str) -> String {
    fn pop(out: &mut String) {
        out.truncate(out.rfind('/').unwrap_or(0));
    }
    let mut input = path;
    let mut out = String::new();
    while !input.is_empty() {
        if let Some(rest) = input
            .strip_prefix("../")
            .or_else(|| input.strip_prefix("./"))
        {
            input = rest;
        } else if input.starts_with("/./") {
            input = &input[2..];
        } else if input == "/." {
            input = "/";
        } else if input.starts_with("/../") {
            input = &input[3..];
            pop(&mut out);
        } else if input == "/.." {
            input = "/";
            pop(&mut out);
        } else if input == "." || input == ".." {
            input = "";
        } else {
            // The first segment, with its leading slash.
            let start = usize::from(input.starts_with('/'));
            let end = input[start..].find('/').map_or(input.len(), |i| i + start);
            out.push_str(&input[..end]);
            input = &input[end..];
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    #[test]
    fn sites_are_safe_file_names() {
        assert_eq!(
            site("https://www.YouTube.com/watch?v=1").as_deref(),
            Some("www.youtube.com")
        );
        assert_eq!(
            site("http://localhost:8080/").as_deref(),
            Some("localhost_8080")
        );
        let v6 = site("http://[::1]:8080/").unwrap();
        assert!(!v6.contains([':', '/']) && v6.ends_with("_8080"), "{v6}");
        assert_eq!(site("~/plan.pdf"), None);
        assert_eq!(site("ftp://example.org"), None);
    }

    #[test]
    fn page_links_are_ranked() {
        let html = r#"<html><head>
            <LINK rel="icon" href="/small.png" sizes="16x16">
            <link rel=stylesheet href=/s.css>
            <link href="/apple.png" rel="apple-touch-icon">
            <link rel='shortcut icon' href='/big.png?v=1&amp;x=2' sizes="192x192 32x32"/>
            <link rel="icon" href="data:image/png;base64,AAAA">
            <link rel="mask-icon" href="/mask.svg">
            <link rel="icon" type="image/svg+xml" href="logo">
        </head>"#;
        assert_eq!(
            icon_links(html),
            ["logo", "/big.png?v=1&x=2", "/apple.png", "/small.png"]
        );
        assert!(icon_links("<link rel=icon").is_empty());
    }

    #[test]
    fn relative_addresses_follow_the_page() {
        let base: Uri = "https://ex.org/a/b/page.html?q=1".parse().unwrap();
        let j = |h: &str| join(&base, h);
        assert_eq!(j("/i.png").as_deref(), Some("https://ex.org/i.png"));
        assert_eq!(j("i.png").as_deref(), Some("https://ex.org/a/b/i.png"));
        assert_eq!(
            j("../i.png?v=2").as_deref(),
            Some("https://ex.org/a/i.png?v=2")
        );
        assert_eq!(
            j("./x/../i.png").as_deref(),
            Some("https://ex.org/a/b/i.png")
        );
        assert_eq!(
            j("//cdn.ex.org/i.png").as_deref(),
            Some("https://cdn.ex.org/i.png")
        );
        assert_eq!(
            j("http://other.org/i.png").as_deref(),
            Some("http://other.org/i.png")
        );
        assert_eq!(j("javascript:alert(1)"), None);
        let root: Uri = "http://ex.org".parse().unwrap();
        assert_eq!(join(&root, "i.ico").as_deref(), Some("http://ex.org/i.ico"));
    }

    /// A redirect goes where it says: a lone query keeps the path, empty
    /// segments stay (RFC 3986, section 5.4).
    #[test]
    fn references_keep_the_exact_path() {
        let api: Uri = "http://ex.org/api/items?page=1".parse().unwrap();
        assert_eq!(
            join(&api, "?page=2").as_deref(),
            Some("http://ex.org/api/items?page=2")
        );
        assert_eq!(
            join(&api, "").as_deref(),
            Some("http://ex.org/api/items?page=1")
        );
        assert_eq!(
            join(&api, "#haut").as_deref(),
            Some("http://ex.org/api/items?page=1")
        );
        assert_eq!(join(&api, "/a//b").as_deref(), Some("http://ex.org/a//b"));
        assert_eq!(
            join(&api, "x//y/../z").as_deref(),
            Some("http://ex.org/api/x//z")
        );
        // References with an authority lose their dot segments too, and keep
        // their query and empty segments.
        for r in [
            "https://cdn.ex.org/assets/../icon.svg",
            "//cdn.ex.org/assets/../icon.svg",
        ] {
            assert_eq!(
                join(&api, r).as_deref(),
                Some(if r.starts_with("//") {
                    "http://cdn.ex.org/icon.svg"
                } else {
                    "https://cdn.ex.org/icon.svg"
                }),
                "{r}"
            );
        }
        assert_eq!(
            join(&api, "http://ex.org/a/./b//c/../d?x=/../y").as_deref(),
            Some("http://ex.org/a/b//d?x=/../y")
        );
        assert_eq!(
            join(&api, "http://ex.org").as_deref(),
            Some("http://ex.org")
        );
        assert_eq!(
            join(&api, "//ex.org?q=1").as_deref(),
            Some("http://ex.org?q=1")
        );
        // The examples of the RFC.
        let base: Uri = "http://a/b/c/d;p?q".parse().unwrap();
        for (r, t) in [
            ("g", "http://a/b/c/g"),
            ("./g", "http://a/b/c/g"),
            ("g/", "http://a/b/c/g/"),
            ("/g", "http://a/g"),
            ("?y", "http://a/b/c/d;p?y"),
            ("g?y", "http://a/b/c/g?y"),
            ("#s", "http://a/b/c/d;p?q"),
            (";x", "http://a/b/c/;x"),
            ("", "http://a/b/c/d;p?q"),
            (".", "http://a/b/c/"),
            ("./", "http://a/b/c/"),
            ("..", "http://a/b/"),
            ("../g", "http://a/b/g"),
            ("../..", "http://a/"),
            ("../../g", "http://a/g"),
            ("../../../g", "http://a/g"),
            ("/./g", "http://a/g"),
            ("/../g", "http://a/g"),
            ("g.", "http://a/b/c/g."),
            ("..g", "http://a/b/c/..g"),
            ("./../g", "http://a/b/g"),
            ("./g/.", "http://a/b/c/g/"),
            ("g/./h", "http://a/b/c/g/h"),
            ("g/../h", "http://a/b/c/h"),
            ("g;x=1/../y", "http://a/b/c/y"),
            ("g?y/./x", "http://a/b/c/g?y/./x"),
        ] {
            assert_eq!(join(&base, r).as_deref(), Some(t), "{r}");
        }
    }

    fn png(size: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(size, size, image::Rgba([200, 30, 30, 255]));
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    /// Serves `routes` (path → body) to `n` requests; other paths get 404.
    fn serve(routes: Vec<(&'static str, Vec<u8>)>, n: usize) -> u16 {
        serve_logged(routes, n).0
    }

    /// [`serve`], with the paths asked for.
    fn serve_logged(
        routes: Vec<(&'static str, Vec<u8>)>,
        n: usize,
    ) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        serve_answers(routes.into_iter().map(|(p, b)| (p, ok(&b))).collect(), n)
    }

    /// A 200 answer carrying `body`.
    fn ok(body: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        out
    }

    /// Serves `routes` (path → whole answer) to `n` requests, other paths get
    /// 404; with the paths asked for.
    fn serve_answers(
        routes: Vec<(&'static str, Vec<u8>)>,
        n: usize,
    ) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let paths = log.clone();
        std::thread::spawn(move || {
            for _ in 0..n {
                let Ok((mut s, _)) = listener.accept() else {
                    return;
                };
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let path = line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_owned();
                paths.lock().unwrap().push(path.clone());
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap() == 0 || h == "\r\n" {
                        break;
                    }
                }
                let answer = routes.iter().find(|(p, _)| *p == path).map_or(
                    &b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"[..],
                    |(_, a)| a,
                );
                s.write_all(answer).unwrap();
            }
        });
        (port, log)
    }

    /// The home page is read, never the key's own address.
    #[test]
    fn the_page_icon_is_downloaded_and_cached() {
        let dir = tempfile::tempdir().unwrap();
        let page = br#"<link rel="icon" href="/missing.png" sizes="512x512">
            <link rel="apple-touch-icon" href="img/touch.png">"#
            .to_vec();
        // The page, the missing icon, then the next one.
        let (port, paths) = serve_logged(vec![("/", page), ("/img/touch.png", png(48))], 3);
        let url = format!("http://127.0.0.1:{port}/porte/ouvrir?jeton=1");
        let path = fetch(&url, dir.path(), "local").unwrap();
        assert_eq!(path, dir.path().join("local.png"));
        let img = image::open(&path).unwrap();
        assert_eq!((img.width(), img.height()), (48, 48));
        assert_eq!(cached(dir.path(), "local"), Some(path));
        assert_eq!(
            *paths.lock().unwrap(),
            ["/", "/missing.png", "/img/touch.png"]
        );
    }

    /// `/favicon.ico` keeps its try after the page's icons, however many.
    #[test]
    fn the_site_favicon_is_always_tried() {
        let home: Uri = "http://ex.org/".parse().unwrap();
        let html: String = (1..=7)
            .map(|i| format!(r#"<link rel="icon" href="/i{i}.png">"#))
            .collect();
        let c = candidates(&home, Some(&home), Some(&html));
        assert_eq!(c.len(), MAX_CANDIDATES + 1);
        assert_eq!(c[0], "http://ex.org/i1.png");
        assert_eq!(c.last().unwrap(), "http://ex.org/favicon.ico");
        // Declared by the page: tried once.
        let html = r#"<link rel="icon" href="/favicon.ico">"#;
        assert_eq!(
            candidates(&home, Some(&home), Some(html)),
            ["http://ex.org/favicon.ico"]
        );
        assert_eq!(candidates(&home, None, None), ["http://ex.org/favicon.ico"]);
    }

    /// An https site never gets its icon over http.
    #[test]
    fn https_sites_keep_https_icons() {
        let home: Uri = "https://ex.org/".parse().unwrap();
        let html = r#"<link rel="icon" href="http://ex.org/a.png" sizes="512x512">
            <link rel="icon" href="//cdn.ex.org/b.png">"#;
        assert_eq!(
            candidates(&home, Some(&home), Some(html)),
            ["https://cdn.ex.org/b.png", "https://ex.org/favicon.ico"]
        );
        // Asked over http, the site answered over https: its page decides.
        let http: Uri = "http://ex.org/".parse().unwrap();
        assert_eq!(
            candidates(&http, Some(&home), Some(html)),
            ["https://cdn.ex.org/b.png", "https://ex.org/favicon.ico"]
        );
        // The https page answered without links (401, unreadable body): its
        // own favicon, never the http home's.
        assert_eq!(
            candidates(&http, Some(&home), None),
            ["https://ex.org/favicon.ico"]
        );
    }

    /// A home page that redirects, then is refused or cannot be read, still
    /// gives the address reached: `/favicon.ico` is asked there.
    #[test]
    fn refused_pages_keep_the_address_reached() {
        for refused in [
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            // A body cut short: the page cannot be read.
            "HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n<html>",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (to, to_paths) = serve_answers(
                vec![
                    ("/login", refused.as_bytes().to_vec()),
                    ("/favicon.ico", ok(&png(8))),
                ],
                2,
            );
            let moved = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{to}/login\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let (from, from_paths) = serve_answers(vec![("/", moved.into_bytes())], 2);
            let url = format!("http://127.0.0.1:{from}/");
            let path = fetch(&url, dir.path(), "s").unwrap_or_else(|e| panic!("{refused}: {e}"));
            assert_eq!(path, dir.path().join("s.png"));
            assert_eq!(*from_paths.lock().unwrap(), ["/"], "{refused}");
            assert_eq!(*to_paths.lock().unwrap(), ["/login", "/favicon.ico"]);
        }
    }

    /// An http home moved to an https address that does not answer (here no
    /// TLS at all, as a failed certificate): its `/favicon.ico` is asked over
    /// https only, never on the http home.
    #[test]
    fn unanswered_https_targets_keep_https() {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let to = listener.local_addr().unwrap().port();
        let tries = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = tries.clone();
        std::thread::spawn(move || {
            for s in listener.incoming() {
                let Ok(mut s) = s else { return };
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = s.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
            }
        });
        let moved = format!(
            "HTTP/1.1 301 Moved Permanently\r\nLocation: https://127.0.0.1:{to}/\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let (from, from_paths) = serve_answers(
            vec![("/", moved.into_bytes()), ("/favicon.ico", ok(&png(8)))],
            2,
        );
        let e = fetch(&format!("http://127.0.0.1:{from}/"), dir.path(), "s").unwrap_err();
        assert!(
            e.contains(&format!("https://127.0.0.1:{to}/favicon.ico")),
            "{e}"
        );
        assert_eq!(*from_paths.lock().unwrap(), ["/"]);
        // The page, then its favicon, both over https.
        assert_eq!(tries.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(cached(dir.path(), "s"), None);
    }

    #[test]
    fn without_links_the_site_favicon_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let svg = b"<?xml version=\"1.0\"?><svg xmlns=\"http://www.w3.org/2000/svg\"/>".to_vec();
        let port = serve(
            vec![("/", b"<p>rien</p>".to_vec()), ("/favicon.ico", svg)],
            2,
        );
        let path = fetch(&format!("http://127.0.0.1:{port}/"), dir.path(), "s").unwrap();
        assert_eq!(path, dir.path().join("s.svg"));
        // A PNG later replaces the SVG.
        store(dir.path(), "s", &png(8)).unwrap();
        assert_eq!(cached(dir.path(), "s"), Some(dir.path().join("s.png")));
        assert!(!dir.path().join("s.svg").exists());
    }

    #[test]
    fn a_site_without_icon_fails_and_keeps_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let port = serve(vec![("/", b"<p>rien</p>".to_vec())], 2);
        let e = fetch(&format!("http://127.0.0.1:{port}/"), dir.path(), "s").unwrap_err();
        assert!(e.contains("404"), "{e}");
        assert_eq!(cached(dir.path(), "s"), None);
    }

    #[test]
    fn downloads_run_in_the_background() {
        let dir = tempfile::tempdir().unwrap();
        let port = serve(vec![("/", b"".to_vec()), ("/favicon.ico", png(16))], 4);
        let url = format!("http://127.0.0.1:{port}/");
        let f = Favicons::new(Some(dir.path().to_owned()));
        assert_eq!(f.status(&url), FaviconStatus::Fetching);
        assert!(f.busy());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !f.poll() {
            assert!(std::time::Instant::now() < deadline, "pas de réponse");
            std::thread::sleep(Duration::from_millis(10));
        }
        let site = format!("127.0.0.1_{port}");
        let icon = dir.path().join(format!("{site}.png"));
        assert_eq!(f.status(&url), FaviconStatus::Ready(icon.clone()));
        assert_eq!(f.icon(&url), Some(icon.clone()));
        // A refresh keeps showing the old icon meanwhile, and is reported once.
        f.refresh(&url);
        assert_eq!(f.status(&url), FaviconStatus::Fetching);
        assert_eq!(f.icon(&url), Some(icon));
        assert_eq!(f.take_requested(), std::slice::from_ref(&url));
        assert!(f.take_requested().is_empty());
        // Not a web page, or no cache: nothing.
        assert_eq!(f.status("~/plan.pdf"), FaviconStatus::None);
        assert_eq!(Favicons::default().status(&url), FaviconStatus::None);
    }
}

#[cfg(test)]
mod live {
    /// Needs the network: `cargo test -p deckoder-script favicon -- --ignored --nocapture`.
    /// `FAVICON_SITES` lists the pages to try, separated by spaces.
    #[test]
    #[ignore]
    fn real_sites_have_icons() {
        let dir = tempfile::tempdir().unwrap();
        let sites =
            std::env::var("FAVICON_SITES").unwrap_or_else(|_| "https://www.rust-lang.org/".into());
        for url in sites.split_whitespace() {
            let site = super::site(url).unwrap();
            match super::fetch(url, dir.path(), &site) {
                Ok(p) => {
                    let len = std::fs::metadata(&p).unwrap().len();
                    let dims = image::image_dimensions(&p)
                        .map(|(w, h)| format!("{w}×{h}"))
                        .unwrap_or_else(|_| "svg".into());
                    println!(
                        "{url} → {} ({dims}, {len} o)",
                        p.file_name().unwrap().display()
                    );
                }
                Err(e) => println!("{url} → échec : {e}"),
            }
        }
    }
}
