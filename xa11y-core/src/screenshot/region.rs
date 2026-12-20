//! Desktop edges stay fractional until the capture grid is known.
use super::{Error, Rect, Result};

/// Logical desktop geometry for a screenshot or mask. Width and height
/// describe half-open intervals. Conversion to pixels depends on the display.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct CaptureRegion {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl From<Rect> for CaptureRegion {
    fn from(r: Rect) -> Self {
        Self {
            x: r.x.into(),
            y: r.y.into(),
            width: r.width.into(),
            height: r.height.into(),
        }
    }
}

impl CaptureRegion {
    /// Check the logical input before opening the desktop backend.
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Result<Self> {
        let region = Self {
            x,
            y,
            width,
            height,
        };
        region.validate()?;
        Ok(region)
    }

    /// Validate even if a caller changed a field after construction.
    pub fn validate(self) -> Result<()> {
        for (field, v) in [("x", self.x), ("y", self.y)] {
            if !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&v) {
                return Err(Error::invalid_action_data(format!(
                    "region.{field} must be a finite signed 32-bit coordinate, got {v}"
                )));
            }
        }
        for (field, v) in [("width", self.width), ("height", self.height)] {
            if !(v > 0.0 && v <= f64::from(u32::MAX)) {
                return Err(Error::invalid_action_data(format!(
                    "region.{field} must be positive, finite and at most 4294967295, got {v}"
                )));
            }
        }
        Ok(())
    }

    /// Largest whole-pixel rectangle contained in this region at the
    /// supplied physical pixels per desktop unit. Round edges, never sizes.
    pub fn inside_pixels(self, scale: f64) -> Result<Rect> {
        self.validate()?;
        if !scale.is_finite() || scale <= 0.0 {
            return Err(Error::invalid_action_data("invalid capture scale"));
        }
        let axis = |start: f64, length: f64| -> Result<(i32, u32)> {
            let left = (start * scale).ceil();
            let size = ((start + length) * scale).floor() - left;
            if !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&left)
                || !(1.0..=f64::from(u32::MAX)).contains(&size)
            {
                return Err(Error::invalid_action_data(
                    "region is empty or out of range after scaling to whole pixels",
                ));
            }
            Ok((left as i32, size as u32))
        };
        let (x, width) = axis(self.x, self.width)?;
        let (y, height) = axis(self.y, self.height)?;
        Ok(Rect {
            x,
            y,
            width,
            height,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantize_after_scaling() {
        let r = CaptureRegion::new(-50.5, 2.5, 101.5, 50.5).unwrap();
        assert_eq!(
            r.inside_pixels(2.0).unwrap(),
            Rect {
                x: -101,
                y: 5,
                width: 203,
                height: 101
            }
        );
        assert_eq!(
            r.inside_pixels(1.0).unwrap(),
            Rect {
                x: -50,
                y: 3,
                width: 101,
                height: 50
            }
        );
        let thin = CaptureRegion::new(0.5, 0.0, 0.5, 1.0).unwrap();
        assert!(thin.inside_pixels(1.0).is_err());
        assert_eq!(thin.inside_pixels(2.0).unwrap().width, 1);
    }

    #[test]
    fn invalid_geometry_never_saturates() {
        for v in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 4294967296.0] {
            assert!(CaptureRegion::new(v, 0., 1., 1.).is_err());
            assert!(CaptureRegion::new(0., 0., 1., v).is_err());
        }
        assert!(CaptureRegion::new(0., 0., 0., 1.).is_err());
        assert!(CaptureRegion::new(0., 0., 1., -0.5).is_err());
        let big = CaptureRegion::new(i32::MAX.into(), 0., 1., 1.).unwrap();
        assert!(big.inside_pixels(2.).is_err());
    }
}
