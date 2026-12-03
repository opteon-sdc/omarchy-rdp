//! How the shared output maps onto the client's desktop.
//!
//! RDP clients pick their own desktop size, and some (Microsoft's Windows App
//! on macOS) insist on it: they confirm their window size even when the server
//! offers a bigger one, then silently drop the parts of updates that fall
//! outside it. So when a client is smaller than the output, the picture is
//! scaled down to fit (keeping the aspect ratio, centred, black bars around)
//! and mouse coordinates are mapped back.

/// A rectangle in desktop coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect16 {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct View {
    /// Size of the shared output, in buffer pixels.
    pub output: (u16, u16),
    /// Desktop size the connected client asked for, if any.
    pub client: Option<(u16, u16)>,
}

impl View {
    pub fn new(output: (u16, u16)) -> Self {
        Self { output, client: None }
    }

    /// Size of the desktop the client sees.
    pub fn desktop(&self) -> (u16, u16) {
        match self.client {
            Some((cw, ch)) if cw > 0 && ch > 0 && (cw < self.output.0 || ch < self.output.1) => (cw, ch),
            _ => self.output,
        }
    }

    /// True when the output is shown 1:1.
    pub fn is_identity(&self) -> bool {
        self.desktop() == self.output
    }

    /// Where the output picture is drawn inside the desktop: scaled down to
    /// fit and centred. Covers the whole desktop when shown 1:1.
    pub fn placement(&self) -> Rect16 {
        let (ow, oh) = (u32::from(self.output.0.max(1)), u32::from(self.output.1.max(1)));
        let (dw, dh) = self.desktop();
        if self.is_identity() {
            return Rect16 { x: 0, y: 0, w: dw, h: dh };
        }
        let (dw32, dh32) = (u32::from(dw), u32::from(dh));
        let (w, h) = if dw32 * oh <= dh32 * ow {
            // Width is the limit.
            (dw32, (oh * dw32 + ow / 2) / ow)
        } else {
            ((ow * dh32 + oh / 2) / oh, dh32)
        };
        // Both fit in u16: they are at most dw / dh.
        let w = w.clamp(1, dw32) as u16;
        let h = h.clamp(1, dh32) as u16;
        Rect16 { x: (dw - w) / 2, y: (dh - h) / 2, w, h }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_or_larger_client_is_one_to_one() {
        let mut v = View::new((1920, 1080));
        assert_eq!(v.desktop(), (1920, 1080));
        v.client = Some((1920, 1080));
        assert!(v.is_identity());
        v.client = Some((2560, 1440));
        assert_eq!(v.desktop(), (1920, 1080));
        assert_eq!(v.placement(), Rect16 { x: 0, y: 0, w: 1920, h: 1080 });
    }

    #[test]
    fn smaller_client_is_letterboxed() {
        // The macOS Windows App on a 13" MacBook Air.
        let v = View { output: (1920, 1080), client: Some((1470, 923)) };
        assert_eq!(v.desktop(), (1470, 923));
        assert_eq!(v.placement(), Rect16 { x: 0, y: 48, w: 1470, h: 827 });

        // Taller-than-wide aspect: bars on the sides.
        let v = View { output: (1920, 1080), client: Some((1600, 600)) };
        assert_eq!(v.placement(), Rect16 { x: 266, y: 0, w: 1067, h: 600 });
    }
}
