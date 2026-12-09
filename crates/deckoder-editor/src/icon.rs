//! The application icon, drawn from `assets/deckoder.svg`.

use resvg::tiny_skia::{Pixmap, Transform};
use resvg::usvg;

const SVG: &str = include_str!("../../../assets/deckoder.svg");

/// The icon as straight-alpha RGBA, `size` pixels square.
pub fn rgba(size: u32) -> Option<egui::IconData> {
    let tree = usvg::Tree::from_str(SVG, &usvg::Options::default(), &Default::default()).ok()?;
    let mut pix = Pixmap::new(size, size)?;
    let scale = size as f32 / tree.size().width().max(tree.size().height());
    resvg::render(
        &tree,
        Transform::from_scale(scale, scale),
        &mut pix.as_mut(),
    );
    let rgba = pix
        .pixels()
        .iter()
        .flat_map(|p| {
            let c = p.demultiply();
            [c.red(), c.green(), c.blue(), c.alpha()]
        })
        .collect();
    Some(egui::IconData {
        rgba,
        width: size,
        height: size,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn icon_renders_with_a_transparent_corner_and_an_opaque_middle() {
        let icon = super::rgba(64).expect("icon");
        assert_eq!(icon.rgba.len(), 64 * 64 * 4);
        let px = |x: usize, y: usize| &icon.rgba[(y * 64 + x) * 4..][..4];
        assert_eq!(px(0, 63)[3], 0, "bottom-left corner is empty");
        assert_eq!(px(32, 40)[3], 255, "front layer is opaque");
    }
}
