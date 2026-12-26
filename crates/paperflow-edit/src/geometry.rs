//! Where the reader shows a page. Marks are given relative to the displayed
//! page (cropped and rotated), while annotation dictionaries use PDF user
//! space. All annotation logic works in the "display frame": points, origin at
//! the bottom left of the displayed page. It converts at the dictionary boundary.
//! For an upright page whose crop box starts at the origin both frames are equal.
use lopdf::Object;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Frame {
    /// Visible box in user space: left, bottom, right, top.
    pub crop: [f32; 4],
    /// Clockwise display rotation: 0, 90, 180 or 270.
    pub rotate: u16,
}

impl Frame {
    /// Width and height of the displayed page.
    pub fn size(&self) -> (f32, f32) {
        let [l, b, r, t] = self.crop;
        if self.rotate.is_multiple_of(180) {
            (r - l, t - b)
        } else {
            (t - b, r - l)
        }
    }
    pub fn to_user(self, [x, y]: [f32; 2]) -> [f32; 2] {
        let [l, b, r, t] = self.crop;
        let h = self.size().1;
        match self.rotate {
            90 => [l + (h - y), b + x],
            180 => [r - x, t - y],
            270 => [r - (h - y), t - x],
            _ => [l + x, b + y],
        }
    }
    pub fn to_display(self, [x, y]: [f32; 2]) -> [f32; 2] {
        let [l, b, r, t] = self.crop;
        let h = self.size().1;
        match self.rotate {
            90 => [y - b, h - (x - l)],
            180 => [r - x, t - y],
            270 => [t - y, h - (r - x)],
            _ => [x - l, y - b],
        }
    }
    fn rect(a: [f32; 2], c: [f32; 2]) -> [f32; 4] {
        [
            a[0].min(c[0]),
            a[1].min(c[1]),
            a[0].max(c[0]),
            a[1].max(c[1]),
        ]
    }
    pub fn rect_to_user(&self, [l, b, r, t]: [f32; 4]) -> [f32; 4] {
        Self::rect(self.to_user([l, b]), self.to_user([r, t]))
    }
    pub fn rect_to_display(self, [l, b, r, t]: [f32; 4]) -> [f32; 4] {
        Self::rect(self.to_display([l, b]), self.to_display([r, t]))
    }
    /// A displacement in the display frame, expressed in user space.
    pub fn delta_to_user(&self, delta: [f32; 2]) -> [f32; 2] {
        let a = self.to_user([0.0, 0.0]);
        let c = self.to_user(delta);
        [c[0] - a[0], c[1] - a[1]]
    }
    /// Orients an appearance drawn upright in the display frame. Absent for
    /// upright pages, so their output does not change.
    pub fn matrix(&self) -> Option<Object> {
        let [a, b, c, d] = match self.rotate {
            90 => [0, 1, -1, 0],
            180 => [-1, 0, 0, -1],
            270 => [0, -1, 1, 0],
            _ => return None,
        };
        Some(Object::Array(
            [a, b, c, d, 0, 0]
                .into_iter()
                .map(|n: i64| Object::Integer(n))
                .collect(),
        ))
    }
}
