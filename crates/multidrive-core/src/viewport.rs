use arc_swap::ArcSwap;
use serde::Serialize;
use std::sync::Arc;

/// Round the encoder's longest edge up to a macroblock, within the u16 wire limit.
pub fn aligned_edge(edge: u16) -> u16 {
    edge.saturating_add(15) & !15
}

#[derive(Debug, Clone, Serialize)]
pub struct ViewportGeometry {
    pub epoch: u64,
    pub video_width: u16,
    pub video_height: u16,
    pub display_width: u16,
    pub display_height: u16,
    pub wire_width: u16,
    pub wire_height: u16,
    pub rotation: u16,
    explicit_wire: bool,
}

fn scale(p: f64, src: u16, dst: u16) -> u32 {
    ((p * f64::from(dst) / f64::from(src)).floor() as u32).min(u32::from(dst) - 1)
}

impl ViewportGeometry {
    /// Input positions arrive in the wire viewport. scrcpy expects a position
    /// paired with the encoded frame dimensions and projects to Android itself.
    pub fn map(&self, x: f64, y: f64) -> (u32, u32) {
        (
            scale(x, self.wire_width, self.video_width),
            scale(y, self.wire_height, self.video_height),
        )
    }
    /// Android display coordinates, with clockwise rotation from video applied.
    pub fn video_to_display(&self, x: u32, y: u32) -> (u32, u32) {
        let (w, h) = (self.video_width, self.video_height);
        let (x, y) = (x.min(u32::from(w) - 1), y.min(u32::from(h) - 1));
        let (x, y, w, h) = match self.rotation {
            90 => (u32::from(h) - 1 - y, x, h, w),
            180 => (u32::from(w) - 1 - x, u32::from(h) - 1 - y, w, h),
            270 => (y, u32::from(w) - 1 - x, h, w),
            _ => (x, y, w, h),
        };
        (
            scale(x.into(), w, self.display_width),
            scale(y.into(), h, self.display_height),
        )
    }
    pub fn display_to_video(&self, x: u32, y: u32) -> (u32, u32) {
        let (w, h) = (self.video_width, self.video_height);
        let (dw, dh) = (self.display_width, self.display_height);
        let (x, y) = (x.min(u32::from(dw) - 1), y.min(u32::from(dh) - 1));
        let (x, y, dw, dh) = match self.rotation {
            90 => (y, u32::from(dw) - 1 - x, dh, dw),
            180 => (u32::from(dw) - 1 - x, u32::from(dh) - 1 - y, dw, dh),
            270 => (u32::from(dh) - 1 - y, x, dh, dw),
            _ => (x, y, dw, dh),
        };
        (scale(x.into(), dw, w), scale(y.into(), dh, h))
    }
}

/// A gesture can pin a snapshot and use matching dimensions for every point.
pub struct ViewportCell(ArcSwap<ViewportGeometry>);
impl ViewportCell {
    pub fn new(width: u16, height: u16) -> Self {
        let (w, h) = (width.max(1), height.max(1));
        Self(ArcSwap::from_pointee(ViewportGeometry {
            epoch: 0,
            video_width: w,
            video_height: h,
            display_width: w,
            display_height: h,
            wire_width: w,
            wire_height: h,
            rotation: 0,
            explicit_wire: false,
        }))
    }
    pub fn load(&self) -> Arc<ViewportGeometry> {
        self.0.load_full()
    }
    fn change(&self, edit: impl Fn(&mut ViewportGeometry)) {
        self.0.rcu(|current| {
            let mut updated = (**current).clone();
            edit(&mut updated);
            updated.epoch += 1;
            Arc::new(updated)
        });
    }
    pub fn set_wire(&self, width: u16, height: u16) {
        self.change(|g| {
            g.explicit_wire = width != 0 && height != 0;
            (g.wire_width, g.wire_height) = if g.explicit_wire {
                (width, height)
            } else {
                (g.video_width, g.video_height)
            };
        });
    }
    pub fn update_video(&self, width: u16, height: u16) {
        if width == 0 || height == 0 {
            return;
        }
        self.change(|g| {
            (g.video_width, g.video_height) = (width, height);
            if !g.explicit_wire {
                (g.wire_width, g.wire_height) = (width, height);
            }
        });
    }
    pub fn resize(&self, width: u16, height: u16) {
        if width != 0 && height != 0 {
            self.change(|g| (g.display_width, g.display_height) = (width, height));
        }
    }
    /// Publish one orientation event without exposing an intermediate epoch
    /// pairing the previous rotation with the new dimensions.
    pub fn reconfigure(
        &self,
        video: (u16, u16),
        display: (u16, u16),
        degrees: u16,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            degrees.is_multiple_of(90),
            "rotation must be a multiple of 90"
        );
        anyhow::ensure!(
            ![video.0, video.1, display.0, display.1].contains(&0),
            "dimensions must be positive"
        );
        self.change(|g| {
            (g.video_width, g.video_height) = video;
            (g.display_width, g.display_height) = display;
            g.rotation = degrees % 360;
            if !g.explicit_wire {
                (g.wire_width, g.wire_height) = video;
            }
        });
        Ok(())
    }
    pub fn set_rotation(&self, degrees: u16) {
        if degrees.is_multiple_of(90) {
            self.change(|g| g.rotation = degrees % 360);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wire_video_display() {
        assert_eq!(aligned_edge(1080), 1088);
        let cell = ViewportCell::new(1080, 2400);
        cell.update_video(540, 1200);
        cell.set_wire(270, 600);
        let g = cell.load();
        assert_eq!(g.map(135., 300.), (270, 600));
        assert_eq!(g.map(-8., 600.), (0, 1199));
        assert_eq!(g.video_to_display(270, 600), (540, 1200));
        assert!(cell.reconfigure((0, 1200), (2400, 1080), 90).is_err());
        cell.reconfigure((540, 1200), (2400, 1080), 90).unwrap();
        let rotated = cell.load();
        assert_eq!(rotated.video_to_display(0, 0), (2398, 0));
        assert_eq!(rotated.display_to_video(2398, 0), (0, 0));
        assert_eq!(g.display_width, 1080);
        assert_eq!(rotated.epoch, g.epoch + 1);
    }
    #[test]
    fn concurrent_changes_keep_epoch_and_pairs() {
        let cell = ViewportCell::new(1, 2);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    for i in 1..=1000 {
                        cell.update_video(i, i * 2);
                        let g = cell.load();
                        assert_eq!(g.wire_width * 2, g.video_height);
                    }
                });
            }
        });
        assert_eq!(cell.load().epoch, 4000);
    }
}
