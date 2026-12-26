//! Device paint state, independent of PDFium. Preserve the source color space
//! when restoring state; converting CMYK/Gray to RGB would change other marks.
use crate::{Error, Result, pdf, require};
use lopdf::{Object, content::Operation};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Paint {
    Gray(f64),
    Rgb([f64; 3]),
    Cmyk([f64; 4]),
}
impl Default for Paint {
    fn default() -> Self {
        Self::Gray(0.0)
    }
}
impl Paint {
    pub fn from_rgb8(rgb: [u8; 3]) -> Self {
        Self::Rgb(rgb.map(|n| f64::from(n) / 255.0))
    }
    pub(crate) fn read(operator: &str, args: &[Object]) -> Result<Self> {
        fn components<const N: usize>(args: &[Object]) -> Result<[f64; N]> {
            require(args.len() == N, "invalid_device_color")?;
            let mut values = [0.0; N];
            for (value, arg) in values.iter_mut().zip(args) {
                *value = pdf::number(arg)?;
                require((0.0..=1.0).contains(value), "invalid_device_color")?;
            }
            Ok(values)
        }
        match operator {
            "g" | "G" => Ok(Self::Gray(components::<1>(args)?[0])),
            "rg" | "RG" => Ok(Self::Rgb(components(args)?)),
            "k" | "K" => Ok(Self::Cmyk(components(args)?)),
            _ => Err(Error::new("invalid_device_color")),
        }
    }
    pub(crate) fn operation(self) -> Operation {
        let (operator, components) = match self {
            Self::Gray(gray) => ("g", vec![gray]),
            Self::Rgb(rgb) => ("rg", rgb.to_vec()),
            Self::Cmyk(cmyk) => ("k", cmyk.to_vec()),
        };
        Operation::new(
            operator,
            components
                .into_iter()
                .map(|n| Object::Real(n as f32))
                .collect(),
        )
    }
    pub(crate) fn close(self, other: Self) -> bool {
        fn eq(a: &[f64], b: &[f64]) -> bool {
            a.iter().zip(b).all(|(a, b)| (a - b).abs() <= 0.000001)
        }
        match (self, other) {
            (Self::Gray(a), Self::Gray(b)) => (a - b).abs() <= 0.000001,
            (Self::Rgb(a), Self::Rgb(b)) => eq(&a, &b),
            (Self::Cmyk(a), Self::Cmyk(b)) => eq(&a, &b),
            _ => false,
        }
    }
    /// Comparison for output that PDFium regenerated: it writes DeviceGray as
    /// DeviceRGB with three equal components. That one rewrite is the same
    /// colour on screen. Any tint, another shade or CMYK is still a change.
    pub(crate) fn close_after_regeneration(self, written: Self) -> bool {
        match (self, written) {
            (Self::Gray(gray), Self::Rgb(rgb)) => rgb.iter().all(|c| (c - gray).abs() <= 0.002),
            _ => self.close(written),
        }
    }
    // CMYK conversion is deliberately left to the native renderer/color
    // management. This is only used for Gray/RGB no-op detection.
    pub(crate) fn rgb8(self) -> Option<[u8; 3]> {
        let values = match self {
            Self::Gray(gray) => [gray; 3],
            Self::Rgb(rgb) => rgb,
            Self::Cmyk(_) => return None,
        };
        Some(values.map(|n| (n * 255.0).round() as u8))
    }
}
