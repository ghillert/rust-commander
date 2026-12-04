//! Details from the original image, independent of the rendered preview size.

use chrono::{FixedOffset, NaiveDateTime};
use exif::{Exif, Field, In, Rational, Reader, Tag, Value};
use std::io::{BufRead, Read, Seek};

#[derive(Default)]
pub(crate) struct ImageMetadata {
    pub format: String,
    pub dimensions: Option<String>,
    pub captured: Option<String>,
    pub camera: Option<String>,
    pub exposure: Option<String>,
    pub location: Option<String>,
}

impl ImageMetadata {
    pub(super) fn raster(format: String, size: Option<(u32, u32)>) -> Self {
        Self {
            format,
            dimensions: size.map(|(width, height)| {
                let megapixels = f64::from(width) * f64::from(height) / 1_000_000.0;
                if megapixels >= 0.1 {
                    format!("{width} × {height} · {megapixels:.1} MP")
                } else {
                    format!("{width} × {height}")
                }
            }),
            ..Self::default()
        }
    }

    pub(super) fn vector([width, height]: [f32; 2]) -> Self {
        Self {
            format: "SVG".into(),
            dimensions: Some(format!("{width} × {height}")),
            ..Self::default()
        }
    }

    pub(super) fn read_exif(&mut self, mut input: impl BufRead + Seek) {
        let mut reader = Reader::new();
        reader.continue_on_error(true);
        let Ok(header) = input.fill_buf() else {
            return;
        };
        let result = if header.starts_with(b"II*\0") || header.starts_with(b"MM\0*") {
            // The library buffers classic TIFF in full. Read the prefix so a large
            // TIFF cannot allocate a second copy for optional preview details.
            const TIFF_EXIF_LIMIT: u64 = 16 * 1024 * 1024;
            let mut prefix = Vec::new();
            if input
                .take(TIFF_EXIF_LIMIT)
                .read_to_end(&mut prefix)
                .is_err()
            {
                return;
            }
            reader.read_raw(prefix)
        } else {
            reader.read_from_container(&mut input)
        };
        let Ok(exif) = result.or_else(|error| error.distill_partial_result(|_| {})) else {
            return;
        };

        self.captured = captured(&exif);
        self.camera = match (ascii(&exif, Tag::Make), ascii(&exif, Tag::Model)) {
            (Some(make), Some(model))
                if !model
                    .to_ascii_lowercase()
                    .starts_with(&make.to_ascii_lowercase()) =>
            {
                Some(format!("{make} {model}"))
            }
            (make, model) => model.or(make).map(str::to_owned),
        };
        let iso = [Tag::ISOSpeed, Tag::PhotographicSensitivity]
            .into_iter()
            .filter_map(|tag| field(&exif, tag)?.value.get_uint(0))
            .find(|&value| value != 0 && value != 65535);
        let exposure = [
            positive_rational(&exif, Tag::FNumber)
                .map(|field| field.display_value().with_unit(&exif).to_string()),
            positive_rational(&exif, Tag::ExposureTime)
                .map(|field| field.display_value().with_unit(&exif).to_string()),
            positive_rational(&exif, Tag::FocalLength)
                .map(|field| field.display_value().with_unit(&exif).to_string()),
            iso.map(|iso| format!("ISO {iso}")),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        self.exposure = (!exposure.is_empty()).then_some(exposure);
        self.location = location(&exif);
    }
}

fn field(exif: &Exif, tag: Tag) -> Option<&Field> {
    exif.get_field(tag, In::PRIMARY)
}

fn ascii(exif: &Exif, tag: Tag) -> Option<&str> {
    let Value::Ascii(values) = &field(exif, tag)?.value else {
        return None;
    };
    let bytes = values.first().filter(|bytes| bytes.len() <= 160)?;
    let text = std::str::from_utf8(bytes).ok()?.trim();
    (!text.is_empty() && !text.chars().any(char::is_control)).then_some(text)
}

fn rationals(exif: &Exif, tag: Tag) -> Option<&[Rational]> {
    let Value::Rational(values) = &field(exif, tag)?.value else {
        return None;
    };
    Some(values)
}

fn positive_rational(exif: &Exif, tag: Tag) -> Option<&Field> {
    let field = field(exif, tag)?;
    if let Value::Rational(values) = &field.value
        && let [
            Rational {
                num: 1..,
                denom: 1..,
            },
        ] = values.as_slice()
    {
        Some(field)
    } else {
        None
    }
}

fn captured(exif: &Exif) -> Option<String> {
    let time =
        NaiveDateTime::parse_from_str(ascii(exif, Tag::DateTimeOriginal)?, "%Y:%m:%d %H:%M:%S")
            .ok()?;
    let mut captured = time.format("%Y-%m-%d %H:%M:%S").to_string();
    if let Some(offset) =
        ascii(exif, Tag::OffsetTimeOriginal).and_then(|value| value.parse::<FixedOffset>().ok())
    {
        captured.push_str(&format!(" UTC{offset}"));
    }
    Some(captured)
}

fn location(exif: &Exif) -> Option<String> {
    let latitude = coordinate(exif, Tag::GPSLatitude, Tag::GPSLatitudeRef, "N", "S", 90.0)?;
    let longitude = coordinate(
        exif,
        Tag::GPSLongitude,
        Tag::GPSLongitudeRef,
        "E",
        "W",
        180.0,
    )?;
    let mut location = format!("{latitude:.5}°, {longitude:.5}°");
    if let Some(altitude) = rationals(exif, Tag::GPSAltitude)
        .and_then(|values| values.first())
        .filter(|altitude| altitude.denom != 0)
    {
        let reference =
            field(exif, Tag::GPSAltitudeRef).map_or(Some(0), |field| field.value.get_uint(0));
        let altitude = altitude.to_f64();
        match reference {
            Some(0) => location.push_str(&format!(" · {altitude:.0} m")),
            Some(1) => location.push_str(&format!(" · −{altitude:.0} m")),
            _ => {}
        }
    }
    Some(location)
}

fn coordinate(
    exif: &Exif,
    tag: Tag,
    reference: Tag,
    positive: &str,
    negative: &str,
    limit: f64,
) -> Option<f64> {
    let [degrees, minutes, seconds] = rationals(exif, tag)? else {
        return None;
    };
    let (degrees, minutes, seconds) = (degrees.to_f64(), minutes.to_f64(), seconds.to_f64());
    let decimal = degrees + minutes / 60.0 + seconds / 3600.0;
    if !(0.0..60.0).contains(&minutes)
        || !(0.0..60.0).contains(&seconds)
        || decimal > limit
        || !decimal.is_finite()
    {
        return None;
    }
    let hemisphere = ascii(exif, reference)?;
    if hemisphere == positive {
        Some(decimal)
    } else if hemisphere == negative {
        Some(-decimal)
    } else {
        None
    }
}
