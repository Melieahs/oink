//! MIME normalization, inventory construction, and payload translation for Linux Wayland.

use std::collections::HashSet;
use std::io::{self, Cursor};

use oink_foundation::clipboard::{ClipData, ClipPlatform, Sensitivity};
use oink_foundation::content::OfferId;

use crate::content::{self, Provider, Translator};
use crate::model::{
    ContentItem, ContentSize, Inventory, ItemId, Medium, NativeFormat, REPRESENTATION_BYTES, Representation,
    RepresentationData, RepresentationId, StandardFormat, Unavailable,
};
use crate::{ClipSnapshot, ClipboardError, NativeSpec};

pub(super) const MIME_TEXT_UTF8: &str = "text/plain;charset=utf-8";
pub(super) const MIME_TEXT: &str = "text/plain";
pub(super) const MIME_UTF8_STRING: &str = "UTF8_STRING";
pub(super) const MIME_HTML: &str = "text/html";
pub(super) const MIME_RTF: &str = "application/rtf";
pub(super) const MIME_TEXT_RTF: &str = "text/rtf";
pub(super) const MIME_PNG: &str = "image/png";
pub(super) const MIME_URI_LIST: &str = "text/uri-list";
pub(super) const MIME_KDE_PASSWORD_HINT: &str = "x-kde-passwordManagerHint";
pub(super) const OWN_MIME_PREFIX: &str = "application/x-oink-own:";

const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
/// Maximum decoded pixel dimensions accepted by PNG conversion (~256 MiB / 4).
const MAX_PIXELS: u64 = REPRESENTATION_BYTES / 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ImageEncoding {
    Jpeg,
    Bmp,
    Tiff,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MimeClass {
    Marker,
    Text,
    Html,
    Rtf,
    Png,
    ConvertibleImage(ImageEncoding),
}

pub(super) fn native_format(mime: &str) -> NativeFormat {
    NativeFormat::Unknown(format!("linux:{mime}"))
}

pub(super) fn mime_from_format(format: &NativeFormat) -> Option<&str> {
    match format {
        NativeFormat::Unknown(name) => name.strip_prefix("linux:"),
        _ => None,
    }
}

fn base_mime(mime: &str) -> &str {
    mime.split(';').next().unwrap_or(mime).trim()
}

pub(super) fn classify_mime(mime: &str) -> Option<MimeClass> {
    if mime.is_empty()
        || mime.len() > 4000
        || mime.contains('\0')
        || mime.starts_with(OWN_MIME_PREFIX)
        || mime.eq_ignore_ascii_case(MIME_KDE_PASSWORD_HINT)
    {
        return None;
    }
    if mime.eq_ignore_ascii_case(crate::dedupe::MARKER_LINUX) {
        return Some(MimeClass::Marker);
    }
    if mime.eq_ignore_ascii_case(MIME_TEXT_UTF8)
        || mime.eq_ignore_ascii_case(MIME_TEXT)
        || mime.eq_ignore_ascii_case(MIME_UTF8_STRING)
    {
        return Some(MimeClass::Text);
    }
    let base = base_mime(mime);
    if base.eq_ignore_ascii_case(MIME_TEXT) {
        let is_utf16 = mime.to_ascii_lowercase().contains("utf-16");
        return (!is_utf16).then_some(MimeClass::Text);
    }
    if base.eq_ignore_ascii_case(MIME_HTML) {
        return Some(MimeClass::Html);
    }
    if base.eq_ignore_ascii_case(MIME_RTF) || base.eq_ignore_ascii_case(MIME_TEXT_RTF) {
        return Some(MimeClass::Rtf);
    }
    if base.eq_ignore_ascii_case(MIME_PNG) || base.eq_ignore_ascii_case("image/x-png") {
        return Some(MimeClass::Png);
    }
    if base.eq_ignore_ascii_case("image/jpeg") || base.eq_ignore_ascii_case("image/jpg") {
        return Some(MimeClass::ConvertibleImage(ImageEncoding::Jpeg));
    }
    if base.eq_ignore_ascii_case("image/bmp")
        || base.eq_ignore_ascii_case("image/x-bmp")
        || base.eq_ignore_ascii_case("image/x-ms-bmp")
    {
        return Some(MimeClass::ConvertibleImage(ImageEncoding::Bmp));
    }
    if base.eq_ignore_ascii_case("image/tiff") || base.eq_ignore_ascii_case("image/x-tiff") {
        return Some(MimeClass::ConvertibleImage(ImageEncoding::Tiff));
    }
    None
}

fn text_rank(mime: &str) -> u8 {
    if mime.eq_ignore_ascii_case(MIME_TEXT_UTF8) {
        0
    } else if mime.eq_ignore_ascii_case(MIME_TEXT) {
        1
    } else if mime.eq_ignore_ascii_case(MIME_UTF8_STRING) {
        2
    } else {
        3
    }
}

fn html_rank(mime: &str) -> u8 {
    if mime.eq_ignore_ascii_case(MIME_HTML) {
        0
    } else if mime.eq_ignore_ascii_case("text/html;charset=utf-8") {
        1
    } else {
        2
    }
}

/// Select and canonically order offered Wayland MIME types into an [`Inventory`].
///
/// Linux offers advertise `ClipPlatform::Unknown` with `NativeFormat::Unknown("linux:<mime>")`
/// so macOS and Windows peers always use portable translation contracts.
pub(super) fn build_inventory(id: OfferId, offered_mimes: &[String]) -> Inventory {
    let mut seen = HashSet::new();
    let mut marker: Option<String> = None;
    let mut texts: Vec<String> = Vec::new();
    let mut htmls: Vec<String> = Vec::new();
    let mut rtfs: Vec<String> = Vec::new();
    let mut pngs: Vec<String> = Vec::new();
    let mut convertible_images: Vec<String> = Vec::new();

    for mime in offered_mimes {
        if !seen.insert(mime.clone()) {
            continue;
        }
        match classify_mime(mime) {
            Some(MimeClass::Marker) if marker.is_none() => marker = Some(mime.clone()),
            Some(MimeClass::Marker) => {}
            Some(MimeClass::Text) => texts.push(mime.clone()),
            Some(MimeClass::Html) => htmls.push(mime.clone()),
            Some(MimeClass::Rtf) => rtfs.push(mime.clone()),
            Some(MimeClass::Png) => pngs.push(mime.clone()),
            Some(MimeClass::ConvertibleImage(_)) => convertible_images.push(mime.clone()),
            None => {}
        }
    }

    texts.sort_by_key(|m| text_rank(m));
    htmls.sort_by_key(|m| html_rank(m));
    // Prefer lossless PNG when available alongside JPEG/BMP/TIFF.
    let images = if !pngs.is_empty() { pngs } else { convertible_images };

    let mut representations = Vec::new();
    let mut push_rep = |mime: String, standard: Option<StandardFormat>| {
        let rep_id = RepresentationId(representations.len() as u32 + 1);
        representations.push(Representation {
            id: rep_id,
            format: native_format(&mime),
            medium: Medium::Bytes,
            aspect: 1,
            index: -1,
            standard,
            data: RepresentationData::Reader {
                size: ContentSize::Unknown,
            },
        });
    };

    if let Some(m) = marker {
        push_rep(m, None);
    }
    for m in texts {
        push_rep(m, Some(StandardFormat::Text));
    }
    for m in htmls {
        push_rep(m, Some(StandardFormat::Html));
    }
    for m in rtfs {
        push_rep(m, Some(StandardFormat::Rtf));
    }
    for m in images {
        push_rep(m, Some(StandardFormat::Png));
    }

    let items = if representations.is_empty() {
        Vec::new()
    } else {
        vec![ContentItem {
            id: ItemId(0),
            file: None,
            virtual_files: false,
            representations,
        }]
    };

    Inventory {
        id,
        platform: ClipPlatform::Unknown,
        items,
        roots: Vec::new(),
    }
}

pub(super) fn decode_utf_text(bytes: &[u8]) -> io::Result<String> {
    let invalid = || content::unavailable(Unavailable::InvalidData);
    let text = match bytes {
        [0xFF, 0xFE, rest @ ..] => decode_utf16(rest, true)?,
        [0xFE, 0xFF, rest @ ..] => decode_utf16(rest, false)?,
        [0xEF, 0xBB, 0xBF, rest @ ..] => std::str::from_utf8(rest).map_err(|_| invalid())?.to_owned(),
        _ => std::str::from_utf8(bytes).map_err(|_| invalid())?.to_owned(),
    };
    let trimmed = text.trim_end_matches('\0');
    Ok(trimmed.replace("\r\n", "\n").replace('\r', "\n"))
}

fn decode_utf16(bytes: &[u8], little_endian: bool) -> io::Result<String> {
    let invalid = || content::unavailable(Unavailable::InvalidData);
    if !bytes.len().is_multiple_of(2) {
        return Err(invalid());
    }
    let words: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| {
            if little_endian {
                u16::from_le_bytes(*b)
            } else {
                u16::from_be_bytes(*b)
            }
        })
        .collect();
    String::from_utf16(&words).map_err(|_| invalid())
}

fn validate_and_encode_png(bytes: &[u8], encoding: Option<ImageEncoding>) -> io::Result<Vec<u8>> {
    let invalid = || content::unavailable(Unavailable::InvalidData);
    match encoding {
        None => {
            if !bytes.starts_with(PNG_MAGIC) {
                return Err(invalid());
            }
            let decoder = png::Decoder::new_with_limits(
                Cursor::new(bytes),
                png::Limits {
                    bytes: REPRESENTATION_BYTES as usize,
                },
            );
            let reader = decoder.read_info().map_err(|_| invalid())?;
            let info = reader.info();
            if u64::from(info.width)
                .checked_mul(u64::from(info.height))
                .is_none_or(|n| n > MAX_PIXELS)
            {
                return Err(content::unavailable(Unavailable::LimitExceeded));
            }
            Ok(bytes.to_vec())
        }
        Some(enc) => {
            let format = match enc {
                ImageEncoding::Jpeg => image::ImageFormat::Jpeg,
                ImageEncoding::Bmp => image::ImageFormat::Bmp,
                ImageEncoding::Tiff => image::ImageFormat::Tiff,
            };
            let decoded = image::load_from_memory_with_format(bytes, format).map_err(|_| invalid())?;
            let (w, h) = (u64::from(decoded.width()), u64::from(decoded.height()));
            if w.checked_mul(h).is_none_or(|n| n > MAX_PIXELS) {
                return Err(content::unavailable(Unavailable::LimitExceeded));
            }
            let rgba = decoded.to_rgba8();
            let mut out = Vec::new();
            let mut encoder = png::Encoder::new(&mut out, rgba.width(), rgba.height());
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .map_err(|_| invalid())?
                .write_image_data(rgba.as_raw())
                .map_err(|_| invalid())?;
            if out.len() as u64 > REPRESENTATION_BYTES {
                return Err(content::unavailable(Unavailable::LimitExceeded));
            }
            Ok(out)
        }
    }
}

pub(super) struct LinuxTranslator;

impl Translator for LinuxTranslator {
    fn standard(&self, rep: &Representation, bytes: &[u8]) -> io::Result<Vec<ClipData>> {
        let Some(mime) = mime_from_format(&rep.format) else {
            return Err(content::unavailable(Unavailable::Unsupported));
        };
        let value = match rep.standard {
            Some(StandardFormat::Text) => ClipData::Text(decode_utf_text(bytes)?),
            Some(StandardFormat::Html) => ClipData::Html(decode_utf_text(bytes)?),
            Some(StandardFormat::Rtf) => {
                let end = bytes.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
                ClipData::Rtf(bytes[..end].to_vec())
            }
            Some(StandardFormat::Png) => {
                let encoding = match classify_mime(mime) {
                    Some(MimeClass::Png) => None,
                    Some(MimeClass::ConvertibleImage(enc)) => Some(enc),
                    _ => return Err(content::unavailable(Unavailable::Unsupported)),
                };
                ClipData::Png(validate_and_encode_png(bytes, encoding)?)
            }
            _ => return Err(content::unavailable(Unavailable::Unsupported)),
        };
        Ok(vec![value])
    }
}

pub(super) fn snapshot_from_provider(provider: &dyn Provider, snapshot: ClipSnapshot) -> ClipSnapshot {
    let inventory = provider.inventory();
    let mut items = Vec::new();
    let mut seen_classes = HashSet::new();
    for rep in inventory.items.iter().flat_map(|i| &i.representations) {
        let Some(standard) = rep.standard else {
            continue;
        };
        if !matches!(
            standard,
            StandardFormat::Text | StandardFormat::Html | StandardFormat::Rtf | StandardFormat::Png
        ) {
            continue;
        }
        let class_key = standard as u8;
        if seen_classes.contains(&class_key) {
            continue;
        }
        let Ok(mut reader) = provider.open(rep.id) else {
            continue;
        };
        let Ok(bytes) = content::read_all(&mut reader) else {
            continue;
        };
        if let Ok(mut translated) = provider.translator().standard_with_source(rep, &bytes, provider) {
            items.append(&mut translated);
            seen_classes.insert(class_key);
        }
    }
    ClipSnapshot {
        items,
        sensitivity: snapshot.sensitivity,
        change_count: snapshot.change_count,
    }
}

pub(super) fn is_kde_secret(bytes: &[u8]) -> bool {
    let trimmed = std::str::from_utf8(bytes).map(|s| s.trim_matches(|c: char| c == '\0' || c.is_whitespace()));
    matches!(trimmed, Ok(v) if v.eq_ignore_ascii_case("secret"))
}

fn is_concealed_marker(platform: ClipPlatform, name: &str, bytes: &[u8]) -> bool {
    let custom = crate::formats::custom(platform, name, bytes.to_vec());
    crate::formats::for_platform(&[custom], ClipPlatform::Mac, Sensitivity::Normal)
        .into_iter()
        .any(|item| matches!(item, ClipData::Custom { name, .. } if name == crate::formats::MAC_MARKERS[0] || name == crate::formats::MAC_MARKERS[1]))
}

/// Prepared Wayland selection MIME payloads ready to publish under `guard`.
pub(super) struct WaylandPayload {
    pub mimes: Vec<(String, Vec<u8>)>,
}

fn map_open_error(error: &io::Error) -> ClipboardError {
    match content::reason(error) {
        Unavailable::Cancelled | Unavailable::Superseded => ClipboardError::Busy,
        reason => ClipboardError::ContentUnavailable(reason),
    }
}

fn is_png_preferred(rep: &Representation) -> bool {
    match &rep.format {
        NativeFormat::Mac(n) => n == "public.png",
        NativeFormat::WindowsRegistered(n) => {
            n.eq_ignore_ascii_case("PNG") || base_mime(n).eq_ignore_ascii_case("image/png")
        }
        NativeFormat::Unknown(n) => n
            .strip_prefix("linux:")
            .is_some_and(|m| base_mime(m).eq_ignore_ascii_case("image/png")),
        _ => false,
    }
}

fn is_text_preferred(rep: &Representation) -> bool {
    match &rep.format {
        NativeFormat::Mac(n) => n == "public.utf8-plain-text",
        NativeFormat::WindowsPredefined(13) => true,
        NativeFormat::Unknown(n) => n.strip_prefix("linux:").is_some_and(|m| m.eq_ignore_ascii_case(MIME_TEXT_UTF8)),
        _ => false,
    }
}

pub(super) fn prepare_native_payload(
    spec: &NativeSpec,
    target: ClipPlatform,
    current: &content::ReaderGuard,
) -> Result<WaylandPayload, ClipboardError> {
    if !spec.files.is_empty() {
        return Err(ClipboardError::FileProviderUnavailable);
    }
    let foreign = spec.inventory.platform != target;

    let mut text_candidates = Vec::new();
    let mut html_candidates = Vec::new();
    let mut rtf_candidates = Vec::new();
    let mut png_candidates = Vec::new();
    let mut url_candidates = Vec::new();
    let mut privacy_candidates = Vec::new();

    for rep in spec.inventory.wanted(target) {
        if matches!(rep.data, RepresentationData::File(_) | RepresentationData::Promise(..)) {
            continue;
        }
        match rep.standard {
            Some(StandardFormat::Text) => text_candidates.push(rep),
            Some(StandardFormat::Html) => html_candidates.push(rep),
            Some(StandardFormat::Rtf) => rtf_candidates.push(rep),
            Some(StandardFormat::Png) => png_candidates.push(rep),
            Some(StandardFormat::Url) => url_candidates.push(rep),
            Some(StandardFormat::Privacy) => privacy_candidates.push(rep),
            None => {}
        }
    }

    text_candidates.sort_by_key(|r| u8::from(!is_text_preferred(r)));
    png_candidates.sort_by_key(|r| u8::from(!is_png_preferred(r)));

    let read_decoded = |candidates: &[&Representation]| -> Result<Option<(ClipData, Option<content::url::Link>)>, ClipboardError> {
        for &rep in candidates {
            current().map_err(|_| ClipboardError::Busy)?;
            let mut reader = match spec.contents.open(rep.id) {
                Ok(r) => r,
                Err(err) => {
                    let mapped = map_open_error(&err);
                    if matches!(mapped, ClipboardError::Busy | ClipboardError::ContentUnavailable(Unavailable::NoProgress)) {
                        return Err(mapped);
                    }
                    continue;
                }
            };
            let bytes = match content::read_all(&mut reader) {
                Ok(b) => b,
                Err(err) => {
                    let mapped = map_open_error(&err);
                    if matches!(mapped, ClipboardError::Busy | ClipboardError::ContentUnavailable(Unavailable::NoProgress)) {
                        return Err(mapped);
                    }
                    continue;
                }
            };
            if rep.standard == Some(StandardFormat::Url) {
                let link = if foreign {
                    content::url::Link::decode(&bytes)
                } else {
                    content::url::capture(spec.contents.as_ref(), &spec.inventory, rep, &bytes, false)
                };
                if let Ok(link) = link {
                    return Ok(Some((ClipData::Text(link.url.clone()), Some(link))));
                }
                continue;
            }
            let decoded = if foreign {
                content::decode_standard(rep, &bytes)
            } else {
                spec.contents
                    .translator()
                    .standard_with_source(rep, &bytes, spec.contents.as_ref())
            };
            if let Ok(mut items) = decoded
                && let Some(item) = items.pop()
            {
                return Ok(Some((item, None)));
            }
        }
        Ok(None)
    };

    let mut concealed = matches!(spec.sensitivity, Sensitivity::Concealed | Sensitivity::Transient);
    for &rep in &privacy_candidates {
        current().map_err(|_| ClipboardError::Busy)?;
        if let Ok(mut reader) = spec.contents.open(rep.id)
            && let Ok(bytes) = content::read_all(&mut reader)
        {
            let decoded = if foreign {
                content::decode_standard(rep, &bytes)
            } else {
                spec.contents
                    .translator()
                    .standard_with_source(rep, &bytes, spec.contents.as_ref())
            };
            if let Ok(items) = decoded {
                for item in items {
                    if let ClipData::Custom { platform, name, bytes } = item
                        && is_concealed_marker(platform, &name, &bytes)
                    {
                        concealed = true;
                    }
                }
            }
        }
    }

    let mut mimes: Vec<(String, Vec<u8>)> = Vec::new();
    let mut has_text = false;

    if let Some((ClipData::Text(text), _)) = read_decoded(&text_candidates)? {
        let bytes = text.into_bytes();
        mimes.push((MIME_TEXT_UTF8.into(), bytes.clone()));
        mimes.push((MIME_TEXT.into(), bytes.clone()));
        mimes.push((MIME_UTF8_STRING.into(), bytes));
        has_text = true;
    }
    if let Some((ClipData::Html(html), _)) = read_decoded(&html_candidates)? {
        mimes.push((MIME_HTML.into(), html.into_bytes()));
    }
    if let Some((ClipData::Rtf(rtf), _)) = read_decoded(&rtf_candidates)? {
        mimes.push((MIME_RTF.into(), rtf.clone()));
        mimes.push((MIME_TEXT_RTF.into(), rtf));
    }
    if let Some((ClipData::Png(png), _)) = read_decoded(&png_candidates)? {
        mimes.push((MIME_PNG.into(), png));
    }
    if let Some((_, Some(link))) = read_decoded(&url_candidates)? {
        let uri_list = format!("{}\r\n", link.url).into_bytes();
        mimes.push((MIME_URI_LIST.into(), uri_list));
        if !has_text {
            let bytes = link.url.into_bytes();
            mimes.push((MIME_TEXT_UTF8.into(), bytes.clone()));
            mimes.push((MIME_TEXT.into(), bytes.clone()));
            mimes.push((MIME_UTF8_STRING.into(), bytes));
        }
    }

    if mimes.is_empty() {
        return Err(ClipboardError::Unsupported);
    }

    if concealed {
        mimes.push((MIME_KDE_PASSWORD_HINT.into(), b"secret".to_vec()));
    }
    if let Some(marker) = crate::dedupe::marker(spec.inventory.id) {
        mimes.push((crate::dedupe::MARKER_LINUX.into(), marker));
    }

    Ok(WaylandPayload { mimes })
}

fn has_mime(mimes: &[(String, Vec<u8>)], name: &str) -> bool {
    mimes.iter().any(|(m, _)| m == name)
}

pub(super) fn prepare_plain_payload(items: &[ClipData], sensitivity: Sensitivity) -> Result<WaylandPayload, ClipboardError> {
    let mut mimes: Vec<(String, Vec<u8>)> = Vec::new();

    for item in items {
        match item {
            ClipData::Text(text) if !has_mime(&mimes, MIME_TEXT_UTF8) => {
                let bytes = text.as_bytes().to_vec();
                mimes.push((MIME_TEXT_UTF8.into(), bytes.clone()));
                mimes.push((MIME_TEXT.into(), bytes.clone()));
                mimes.push((MIME_UTF8_STRING.into(), bytes));
            }
            ClipData::Html(html) if !has_mime(&mimes, MIME_HTML) => {
                mimes.push((MIME_HTML.into(), html.as_bytes().to_vec()));
            }
            ClipData::Rtf(rtf) if !has_mime(&mimes, MIME_RTF) => {
                mimes.push((MIME_RTF.into(), rtf.clone()));
                mimes.push((MIME_TEXT_RTF.into(), rtf.clone()));
            }
            ClipData::Png(png) if !has_mime(&mimes, MIME_PNG) => {
                mimes.push((MIME_PNG.into(), png.clone()));
            }
            _ => {}
        }
    }

    if mimes.is_empty() {
        return Err(ClipboardError::Unsupported);
    }

    if matches!(sensitivity, Sensitivity::Concealed | Sensitivity::Transient)
        && !has_mime(&mimes, MIME_KDE_PASSWORD_HINT)
    {
        mimes.push((MIME_KDE_PASSWORD_HINT.into(), b"secret".to_vec()));
    }
    Ok(WaylandPayload { mimes })
}

#[cfg(test)]
mod tests {
    use super::*;
    use oink_foundation::DeviceId;
    use oink_foundation::content::ClipId;

    fn sample_offer_id() -> OfferId {
        OfferId {
            clip: ClipId {
                origin: DeviceId([7; 32]),
                seq: 12,
            },
            generation: 12,
        }
    }

    #[test]
    fn build_inventory_orders_canonical_formats_and_ignores_private_metadata() {
        let offered = vec![
            "application/x-qt-windows-mime;value=\"Foo\"".to_owned(),
            "UTF8_STRING".to_owned(),
            "x-kde-passwordManagerHint".to_owned(),
            "image/jpeg".to_owned(),
            "text/plain".to_owned(),
            "image/png".to_owned(),
            "text/plain;charset=utf-8".to_owned(),
            "application/x-oink-own:42".to_owned(),
            "application/x-oink-clip".to_owned(),
        ];
        let inv = build_inventory(sample_offer_id(), &offered);
        assert_eq!(inv.platform, ClipPlatform::Unknown);
        assert!(inv.validate().is_ok());

        let reps = &inv.items[0].representations;
        let mimes: Vec<_> = reps.iter().filter_map(|r| mime_from_format(&r.format)).collect();
        // Marker first, then UTF-8 text ordered best-first, then lossless PNG only (JPEG dropped).
        assert_eq!(
            mimes,
            vec![
                "application/x-oink-clip",
                "text/plain;charset=utf-8",
                "text/plain",
                "UTF8_STRING",
                "image/png",
            ]
        );
        assert_eq!(reps[0].standard, None);
        assert_eq!(reps[1].standard, Some(StandardFormat::Text));
        assert_eq!(reps[4].standard, Some(StandardFormat::Png));
    }

    #[test]
    fn linux_translator_decodes_utf8_utf16_and_bmp_to_png() {
        let tr = LinuxTranslator;

        let text_rep = Representation {
            id: RepresentationId(1),
            format: native_format(MIME_TEXT_UTF8),
            medium: Medium::Bytes,
            aspect: 1,
            index: -1,
            standard: Some(StandardFormat::Text),
            data: RepresentationData::Reader {
                size: ContentSize::Unknown,
            },
        };
        assert_eq!(
            tr.standard(&text_rep, b"hello\r\nworld\0").unwrap(),
            vec![ClipData::Text("hello\nworld".into())]
        );

        let html_rep = Representation {
            id: RepresentationId(2),
            format: native_format(MIME_HTML),
            medium: Medium::Bytes,
            aspect: 1,
            index: -1,
            standard: Some(StandardFormat::Html),
            data: RepresentationData::Reader {
                size: ContentSize::Unknown,
            },
        };
        let mut utf16 = vec![0xFF, 0xFE];
        utf16.extend("<b>hi</b>".encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(
            tr.standard(&html_rep, &utf16).unwrap(),
            vec![ClipData::Html("<b>hi</b>".into())]
        );

        let bmp_rep = Representation {
            id: RepresentationId(3),
            format: native_format("image/bmp"),
            medium: Medium::Bytes,
            aspect: 1,
            index: -1,
            standard: Some(StandardFormat::Png),
            data: RepresentationData::Reader {
                size: ContentSize::Unknown,
            },
        };
        let img = image::RgbaImage::from_raw(2, 2, vec![255; 16]).unwrap();
        let mut bmp_bytes = Vec::new();
        img.write_to(&mut Cursor::new(&mut bmp_bytes), image::ImageFormat::Bmp)
            .unwrap();
        let out = tr.standard(&bmp_rep, &bmp_bytes).unwrap();
        assert!(matches!(&out[0], ClipData::Png(b) if b.starts_with(PNG_MAGIC)));
    }

    #[test]
    fn kde_password_hint_detects_secret_cleanly() {
        assert!(is_kde_secret(b"secret"));
        assert!(is_kde_secret(b"secret\0\n"));
        assert!(!is_kde_secret(b"public"));
    }

    #[test]
    fn marker_stripping_works_for_linux_native_format() {
        let inv = build_inventory(sample_offer_id(), &["application/x-oink-clip".into(), MIME_TEXT_UTF8.into()]);
        struct Stub(Inventory);
        impl Provider for Stub {
            fn inventory(&self) -> Inventory {
                self.0.clone()
            }
            fn open(&self, id: RepresentationId) -> io::Result<crate::FileReader> {
                if id == RepresentationId(1) {
                    Ok(Box::new(Cursor::new(crate::dedupe::marker(sample_offer_id()).unwrap())))
                } else {
                    Ok(Box::new(Cursor::new(b"hello".to_vec())))
                }
            }
            fn translator(&self) -> std::sync::Arc<dyn Translator> {
                std::sync::Arc::new(LinuxTranslator)
            }
        }
        let provider = std::sync::Arc::new(Stub(inv));
        assert_eq!(crate::dedupe::read_marker(provider.as_ref()), Some(sample_offer_id()));
        let stripped = crate::dedupe::without_marker(provider).unwrap();
        assert_eq!(stripped.inventory().items[0].representations.len(), 1);
    }

    #[test]
    fn prepare_native_payload_translates_foreign_formats_privacy_and_url() {
        use std::sync::Arc;
        let url_json = content::url::Link {
            url: "https://example.org/hello".into(),
            title: Some("Title".into()),
        }
        .encode()
        .unwrap();

        let id = sample_offer_id();
        let inv = Inventory {
            id,
            platform: ClipPlatform::Windows,
            roots: Vec::new(),
            items: vec![ContentItem {
                id: ItemId(0),
                file: None,
                virtual_files: false,
                representations: vec![
                    Representation {
                        id: RepresentationId(1),
                        format: NativeFormat::WindowsRegistered("UniformResourceLocatorW".into()),
                        medium: Medium::HGlobal,
                        aspect: 1,
                        index: -1,
                        standard: Some(StandardFormat::Url),
                        data: RepresentationData::Inline(url_json),
                    },
                    Representation {
                        id: RepresentationId(2),
                        format: NativeFormat::WindowsRegistered("ExcludeClipboardContentFromMonitorProcessing".into()),
                        medium: Medium::HGlobal,
                        aspect: 1,
                        index: -1,
                        standard: Some(StandardFormat::Privacy),
                        data: RepresentationData::Inline(vec![0; 4]),
                    },
                ],
            }],
        };
        struct ForeignStub(Inventory);
        impl Provider for ForeignStub {
            fn inventory(&self) -> Inventory {
                self.0.clone()
            }
            fn open(&self, id: RepresentationId) -> io::Result<crate::FileReader> {
                let bytes = self
                    .0
                    .items[0]
                    .representations
                    .iter()
                    .find(|r| r.id == id)
                    .and_then(|r| match &r.data {
                        RepresentationData::Inline(b) => Some(b.clone()),
                        _ => None,
                    })
                    .ok_or_else(|| content::unavailable(Unavailable::NoSuchItem))?;
                Ok(Box::new(Cursor::new(bytes)))
            }
            fn translator(&self) -> Arc<dyn Translator> {
                Arc::new(LinuxTranslator)
            }
        }
        let spec = NativeSpec {
            inventory: inv.clone(),
            contents: Arc::new(ForeignStub(inv)),
            files: Vec::new(),
            file_contents: None,
            sensitivity: Sensitivity::Normal,
        };
        let guard: content::ReaderGuard = Arc::new(|| Ok(()));
        let payload = prepare_native_payload(&spec, ClipPlatform::Mac, &guard).unwrap();
        let map: std::collections::HashMap<_, _> = payload.mimes.into_iter().collect();
        assert_eq!(map.get(MIME_URI_LIST).map(Vec::as_slice), Some(b"https://example.org/hello\r\n".as_slice()));
        assert_eq!(map.get(MIME_TEXT_UTF8).map(Vec::as_slice), Some(b"https://example.org/hello".as_slice()));
        assert_eq!(map.get(MIME_KDE_PASSWORD_HINT).map(Vec::as_slice), Some(b"secret".as_slice()));
        assert_eq!(
            map.get(crate::dedupe::MARKER_LINUX).and_then(|b| crate::dedupe::parse_marker(b)),
            Some(id)
        );
    }
}
