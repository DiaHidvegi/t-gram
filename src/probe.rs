//! Minimal, bounds-checked readers for the media metadata Telegram needs to
//! show a file the way it originally appeared (video size and duration,
//! voice duration, sticker size, thumbnail size).
//!
//! Inputs are untrusted. Every reader only looks at headers, reads a bounded
//! number of bytes, never panics, and returns `None` for anything it does not
//! understand; probing is best-effort and never fatal.

use std::io::{Read, Seek, SeekFrom};

/// Largest `moov` box read into memory.
const MAX_MOOV_BYTES: u64 = 32 * 1024 * 1024;
/// Most boxes visited at one nesting level.
const MAX_BOXES: usize = 4096;
/// Bytes read from the end of an Ogg file to find the last page.
const OGG_TAIL_BYTES: u64 = 256 * 1024;

/// Video properties from an MP4/MOV container.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoInfo {
    /// Display width (after rotation), 0 for audio-only files.
    pub width: u32,
    /// Display height (after rotation), 0 for audio-only files.
    pub height: u32,
    /// Duration in seconds.
    pub duration: f64,
    /// The index (`moov`) comes before the data, so playback can start
    /// while downloading.
    pub streamable: bool,
}

fn be_u16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(
        b.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}
fn be_u32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        b.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}
fn be_i32(b: &[u8], at: usize) -> Option<i32> {
    Some(i32::from_be_bytes(
        b.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}
fn be_u64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(
        b.get(at..at.checked_add(8)?)?.try_into().ok()?,
    ))
}
fn le_u16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        b.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}
fn le_u24(b: &[u8], at: usize) -> Option<u32> {
    let s = b.get(at..at.checked_add(3)?)?;
    Some(u32::from(*s.first()?) | u32::from(*s.get(1)?) << 8 | u32::from(*s.get(2)?) << 16)
}
fn le_i64(b: &[u8], at: usize) -> Option<i64> {
    Some(i64::from_le_bytes(
        b.get(at..at.checked_add(8)?)?.try_into().ok()?,
    ))
}

/// An ISO-BMFF box: type, payload range within the parent buffer.
struct BoxRef {
    kind: [u8; 4],
    payload_start: usize,
    payload_end: usize,
}

/// Iterate the boxes inside `buf`.
fn boxes(buf: &[u8]) -> impl Iterator<Item = BoxRef> + '_ {
    let mut pos = 0usize;
    let mut count = 0usize;
    std::iter::from_fn(move || {
        count += 1;
        if count > MAX_BOXES || pos >= buf.len() {
            return None;
        }
        let size32 = be_u32(buf, pos)?;
        let kind: [u8; 4] = buf.get(pos + 4..pos + 8)?.try_into().ok()?;
        let (header, size) = match size32 {
            0 => (8usize, (buf.len() - pos) as u64),
            1 => (16usize, be_u64(buf, pos + 8)?),
            n => (8usize, u64::from(n)),
        };
        let size = usize::try_from(size).ok()?;
        if size < header {
            return None;
        }
        let end = pos.checked_add(size)?;
        if end > buf.len() {
            return None;
        }
        let item = BoxRef {
            kind,
            payload_start: pos + header,
            payload_end: end,
        };
        pos = end;
        Some(item)
    })
}

/// Read video dimensions, rotation and duration from an MP4/MOV file.
pub fn mp4<R: Read + Seek>(file: &mut R, len: u64) -> Option<VideoInfo> {
    // Walk top-level boxes by seeking, to find `moov` without reading `mdat`.
    let mut pos = 0u64;
    let mut moov: Option<(u64, u64)> = None;
    let mut mdat_seen = false;
    let mut streamable = false;
    for _ in 0..MAX_BOXES {
        if pos.checked_add(8)? > len {
            break;
        }
        file.seek(SeekFrom::Start(pos)).ok()?;
        let mut header = [0u8; 16];
        file.read_exact(header.get_mut(..8)?).ok()?;
        let size32 = be_u32(&header, 0)?;
        let kind: [u8; 4] = header.get(4..8)?.try_into().ok()?;
        let (header_len, size) = match size32 {
            0 => (8u64, len - pos),
            1 => {
                file.read_exact(header.get_mut(8..16)?).ok()?;
                (16u64, be_u64(&header, 8)?)
            }
            n => (8u64, u64::from(n)),
        };
        if size < header_len || pos.checked_add(size)? > len {
            break;
        }
        match &kind {
            b"moov" => {
                moov = Some((pos + header_len, size - header_len));
                streamable = !mdat_seen;
                break;
            }
            b"mdat" => mdat_seen = true,
            _ => {}
        }
        pos += size;
    }
    let (start, moov_len) = moov?;
    if moov_len > MAX_MOOV_BYTES {
        return None;
    }
    let mut buf = vec![0u8; usize::try_from(moov_len).ok()?];
    file.seek(SeekFrom::Start(start)).ok()?;
    file.read_exact(&mut buf).ok()?;

    let mut duration = None;
    let mut size: Option<(u32, u32)> = None;
    for b in boxes(&buf) {
        let payload = buf.get(b.payload_start..b.payload_end)?;
        match &b.kind {
            b"mvhd" => duration = mvhd_duration(payload),
            b"trak" if size.is_none() => {
                size = boxes(payload)
                    .filter(|t| &t.kind == b"tkhd")
                    .find_map(|t| tkhd_size(payload.get(t.payload_start..t.payload_end)?));
            }
            _ => {}
        }
    }
    let duration = duration?;
    let (width, height) = size.unwrap_or((0, 0));
    Some(VideoInfo {
        width,
        height,
        duration,
        streamable,
    })
}

fn mvhd_duration(p: &[u8]) -> Option<f64> {
    let (timescale, duration) = match p.first()? {
        0 => (be_u32(p, 12)?, u64::from(be_u32(p, 16)?)),
        1 => (be_u32(p, 20)?, be_u64(p, 24)?),
        _ => return None,
    };
    if timescale == 0 || duration == u64::MAX || duration == u64::from(u32::MAX) {
        return None;
    }
    let seconds = duration as f64 / f64::from(timescale);
    (seconds.is_finite() && (0.0..1.0e7).contains(&seconds)).then_some(seconds)
}

/// Display size of a video track (`tkhd`), honouring 90°/270° rotation.
/// Returns `None` for tracks without a picture (audio).
fn tkhd_size(p: &[u8]) -> Option<(u32, u32)> {
    let matrix = match p.first()? {
        0 => 40,
        1 => 52,
        _ => return None,
    };
    let width = be_u32(p, matrix + 36)? >> 16;
    let height = be_u32(p, matrix + 40)? >> 16;
    if width == 0 || height == 0 || width > 16384 || height > 16384 {
        return None;
    }
    let a = be_i32(p, matrix)?;
    let b = be_i32(p, matrix + 4)?;
    let c = be_i32(p, matrix + 12)?;
    let d = be_i32(p, matrix + 16)?;
    let rotated = a == 0 && d == 0 && b != 0 && c != 0;
    Some(if rotated {
        (height, width)
    } else {
        (width, height)
    })
}

/// Duration of an Ogg Opus file (voice messages), from the granule
/// position of the last page minus the pre-skip.
pub fn ogg_opus_duration<R: Read + Seek>(file: &mut R, len: u64) -> Option<f64> {
    let mut head = vec![0u8; usize::try_from(len.min(4096)).ok()?];
    file.seek(SeekFrom::Start(0)).ok()?;
    file.read_exact(&mut head).ok()?;
    if head.get(..4)? != b"OggS" {
        return None;
    }
    let segments = usize::from(*head.get(26)?);
    let packet = 27 + segments;
    if head.get(packet..packet + 8)? != b"OpusHead" {
        return None;
    }
    let pre_skip = i64::from(le_u16(&head, packet + 10)?);

    let tail_len = len.min(OGG_TAIL_BYTES);
    let mut tail = vec![0u8; usize::try_from(tail_len).ok()?];
    file.seek(SeekFrom::Start(len - tail_len)).ok()?;
    file.read_exact(&mut tail).ok()?;
    let mut end = tail.len();
    while let Some(at) = tail.get(..end)?.windows(4).rposition(|w| w == b"OggS") {
        let granule = le_i64(&tail, at + 6);
        if tail.get(at + 4) == Some(&0) {
            if let Some(granule) = granule.filter(|g| *g > pre_skip) {
                let seconds = (granule - pre_skip) as f64 / 48_000.0;
                return (seconds < 1.0e7).then_some(seconds);
            }
        }
        end = at;
    }
    None
}

/// Pixel size of a WebP image (stickers).
pub fn webp_size(b: &[u8]) -> Option<(u32, u32)> {
    if b.get(..4)? != b"RIFF" || b.get(8..12)? != b"WEBP" {
        return None;
    }
    let size = match b.get(12..16)? {
        b"VP8 " => {
            if b.get(23..26)? != [0x9d, 0x01, 0x2a] {
                return None;
            }
            (
                u32::from(le_u16(b, 26)? & 0x3fff),
                u32::from(le_u16(b, 28)? & 0x3fff),
            )
        }
        b"VP8L" => {
            if *b.get(20)? != 0x2f {
                return None;
            }
            let b0 = u32::from(*b.get(21)?);
            let b1 = u32::from(*b.get(22)?);
            let b2 = u32::from(*b.get(23)?);
            let b3 = u32::from(*b.get(24)?);
            (
                1 + (b0 | (b1 & 0x3f) << 8),
                1 + ((b1 >> 6) | b2 << 2 | (b3 & 0x0f) << 10),
            )
        }
        b"VP8X" => (1 + le_u24(b, 24)?, 1 + le_u24(b, 27)?),
        _ => return None,
    };
    (size.0 > 0 && size.1 > 0).then_some(size)
}

/// Pixel size of a JPEG image (thumbnails).
pub fn jpeg_size(b: &[u8]) -> Option<(u32, u32)> {
    if b.get(..2)? != [0xff, 0xd8] {
        return None;
    }
    let mut i = 2usize;
    for _ in 0..1000 {
        if *b.get(i)? != 0xff {
            return None;
        }
        while *b.get(i)? == 0xff {
            i += 1;
        }
        let marker = *b.get(i)?;
        i += 1;
        if marker == 0xd8 || marker == 0x01 || (0xd0..=0xd7).contains(&marker) {
            continue;
        }
        if marker == 0xd9 || marker == 0xda {
            return None;
        }
        let length = usize::from(be_u16(b, i)?);
        if length < 2 {
            return None;
        }
        if (0xc0..=0xcf).contains(&marker) && ![0xc4, 0xc8, 0xcc].contains(&marker) {
            let height = u32::from(be_u16(b, i + 3)?);
            let width = u32::from(be_u16(b, i + 5)?);
            return (width > 0 && height > 0).then_some((width, height));
        }
        i = i.checked_add(length)?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn mp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    fn mvhd(timescale: u32, duration: u32) -> Vec<u8> {
        let mut p = vec![0u8; 100];
        p[12..16].copy_from_slice(&timescale.to_be_bytes());
        p[16..20].copy_from_slice(&duration.to_be_bytes());
        mp4_box(b"mvhd", &p)
    }

    fn tkhd(width: u32, height: u32, rotate: bool) -> Vec<u8> {
        let mut p = vec![0u8; 84];
        let one = 0x0001_0000i32;
        let (a, b, c, d) = if rotate {
            (0, one, -one, 0)
        } else {
            (one, 0, 0, one)
        };
        p[40..44].copy_from_slice(&a.to_be_bytes());
        p[44..48].copy_from_slice(&b.to_be_bytes());
        p[52..56].copy_from_slice(&c.to_be_bytes());
        p[56..60].copy_from_slice(&d.to_be_bytes());
        p[76..80].copy_from_slice(&(width << 16).to_be_bytes());
        p[80..84].copy_from_slice(&(height << 16).to_be_bytes());
        mp4_box(b"tkhd", &p)
    }

    fn movie(moov_first: bool, rotate: bool) -> Vec<u8> {
        let audio = mp4_box(b"trak", &tkhd(0, 0, false));
        let video = mp4_box(b"trak", &tkhd(1920, 1080, rotate));
        let moov = mp4_box(b"moov", &[mvhd(1000, 26_500), audio, video].concat());
        let mdat = mp4_box(b"mdat", &[0u8; 64]);
        let ftyp = mp4_box(b"ftyp", b"isom0000");
        if moov_first {
            [ftyp, moov, mdat].concat()
        } else {
            [ftyp, mdat, moov].concat()
        }
    }

    #[test]
    fn mp4_dimensions_rotation_duration() {
        let data = movie(true, false);
        let info = mp4(&mut Cursor::new(&data), data.len() as u64).unwrap();
        assert_eq!((info.width, info.height), (1920, 1080));
        assert!((info.duration - 26.5).abs() < 1e-9);
        assert!(info.streamable);

        let data = movie(false, true);
        let info = mp4(&mut Cursor::new(&data), data.len() as u64).unwrap();
        assert_eq!((info.width, info.height), (1080, 1920));
        assert!(!info.streamable);
    }

    #[test]
    fn mp4_garbage_is_none() {
        for data in [
            vec![],
            b"not an mp4 at all".to_vec(),
            vec![0xff; 64],
            [0u32.to_be_bytes(), *b"moov"].concat(),
            [1u32.to_be_bytes(), *b"moov", [0xff; 4], [0xff; 4]].concat(),
            mp4_box(b"moov", &mp4_box(b"mvhd", &[1, 0, 0])),
        ] {
            assert_eq!(mp4(&mut Cursor::new(&data), data.len() as u64), None);
        }
        // Truncated real file.
        let data = movie(true, false);
        for cut in 0..data.len() {
            let _ = mp4(&mut Cursor::new(&data[..cut]), cut as u64);
        }
    }

    fn ogg_page(granule: i64, body: &[u8]) -> Vec<u8> {
        let mut p = b"OggS".to_vec();
        p.push(0);
        p.push(0);
        p.extend_from_slice(&granule.to_le_bytes());
        p.extend_from_slice(&[0u8; 12]);
        p.push(1);
        p.push(body.len() as u8);
        p.extend_from_slice(body);
        p
    }

    #[test]
    fn opus_duration() {
        let mut head = b"OpusHead".to_vec();
        head.extend_from_slice(&[1, 1]);
        head.extend_from_slice(&312u16.to_le_bytes());
        head.extend_from_slice(&[0u8; 7]);
        let data = [
            ogg_page(0, &head),
            ogg_page(-1, b"OpusTags"),
            ogg_page(48_000 * 18 + 312, &[0u8; 10]),
        ]
        .concat();
        let d = ogg_opus_duration(&mut Cursor::new(&data), data.len() as u64).unwrap();
        assert!((d - 18.0).abs() < 1e-9);
        assert_eq!(ogg_opus_duration(&mut Cursor::new(b"OggS"), 4), None);
        for cut in 0..data.len() {
            let _ = ogg_opus_duration(&mut Cursor::new(&data[..cut]), cut as u64);
        }
    }

    #[test]
    fn webp_sizes() {
        let mut vp8x = b"RIFF\0\0\0\0WEBPVP8X".to_vec();
        vp8x.extend_from_slice(&[0u8; 8]);
        vp8x.extend_from_slice(&[0xff, 0x01, 0x00, 0xa8, 0x01, 0x00]); // 512 x 425
        assert_eq!(webp_size(&vp8x), Some((512, 425)));
        let mut vp8 = b"RIFF\0\0\0\0WEBPVP8 ".to_vec();
        vp8.extend_from_slice(&[0u8; 7]);
        vp8.extend_from_slice(&[0x9d, 0x01, 0x2a, 0x00, 0x02, 0x00, 0x02]);
        assert_eq!(webp_size(&vp8), Some((512, 512)));
        assert_eq!(webp_size(b"RIFF"), None);
        assert_eq!(webp_size(b"RIFF\0\0\0\0WEBPVP8L\0\0\0\0\x2f"), None);
    }

    #[test]
    fn jpeg_sizes() {
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x04, 0x00, 0x00];
        jpeg.extend_from_slice(&[0xff, 0xc0, 0x00, 0x11, 0x08, 0x00, 0xb4, 0x01, 0x40]);
        assert_eq!(jpeg_size(&jpeg), Some((320, 180)));
        assert_eq!(jpeg_size(&[0xff, 0xd8, 0xff, 0xda]), None);
        assert_eq!(jpeg_size(&[0xff, 0xd8, 0xff, 0xe0, 0x00, 0x00]), None);
        assert_eq!(jpeg_size(b"GIF89a"), None);
        for cut in 0..jpeg.len() {
            let _ = jpeg_size(&jpeg[..cut]);
        }
    }
}
