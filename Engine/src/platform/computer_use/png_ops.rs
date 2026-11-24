//! Pure-Rust in-tree PNG decoder, encoder (PNG Sub-filter + RFC 1951 LZ77
//! Fixed-Huffman + RFC 1950 zlib), window cropper, and bilinear downscaler.
//!
//! Eliminates external dependencies on `python3-gi` (`GdkPixbuf`), ImageMagick
//! `convert`, PowerShell `System.Drawing`, and `sips` across Linux, Windows,
//! and macOS, while also encoding raw Win32 `PrintWindow`/`BitBlt` BGRA buffers
//! directly into compact PNG files in a few milliseconds.

use std::path::Path;

use crate::error::{Error, Result};

const PNG_SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
const MAX_PNG_PIXELS: usize = 64 * 1024 * 1024; // 64 MP safety cap

/// Decode an 8-bit or 16-bit non-interlaced PNG image into `(width, height, rgba8)`.
pub fn decode_png_rgba(data: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    if data.len() < 33 || data[0..8] != PNG_SIG {
        return Err(Error::tool("invalid PNG signature"));
    }
    let mut pos = 8usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut bit_depth = 0u8;
    let mut color_type = 0u8;
    let mut interlace = 0u8;
    let mut saw_ihdr = false;
    let mut palette: Vec<[u8; 3]> = Vec::new();
    let mut trns: Vec<u8> = Vec::new();
    let mut idat = Vec::new();

    while pos + 12 <= data.len() {
        let len =
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let kind = &data[pos + 4..pos + 8];
        let start = pos + 8;
        let end = start
            .checked_add(len)
            .ok_or_else(|| Error::tool("corrupt PNG chunk length"))?;
        if end + 4 > data.len() {
            break;
        }
        let chunk = &data[start..end];
        match kind {
            b"IHDR" => {
                if chunk.len() < 13 {
                    return Err(Error::tool("truncated PNG IHDR"));
                }
                width = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                height = u32::from_be_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
                bit_depth = chunk[8];
                color_type = chunk[9];
                interlace = chunk[12];
                saw_ihdr = true;
            }
            b"PLTE" => {
                palette.clear();
                for rgb in chunk.chunks_exact(3) {
                    palette.push([rgb[0], rgb[1], rgb[2]]);
                }
            }
            b"tRNS" => {
                trns = chunk.to_vec();
            }
            b"IDAT" => {
                idat.extend_from_slice(chunk);
            }
            b"IEND" => break,
            _ => {}
        }
        pos = end + 4;
    }

    if !saw_ihdr || width == 0 || height == 0 {
        return Err(Error::tool("missing or zero-sized PNG IHDR"));
    }
    if interlace != 0 {
        return Err(Error::tool("interlaced PNG is not supported"));
    }
    let pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| Error::tool("PNG dimensions overflow"))?;
    if pixels > MAX_PNG_PIXELS {
        return Err(Error::tool("PNG exceeds maximum pixel limit"));
    }

    let channels: usize = match color_type {
        0 => 1,
        2 => 3,
        3 => 1,
        4 => 2,
        6 => 4,
        _ => return Err(Error::tool("unsupported PNG color type")),
    };
    if !matches!(bit_depth, 8 | 16) {
        return Err(Error::tool("unsupported PNG bit depth"));
    }
    let bytes_per_sample = (bit_depth as usize) / 8;
    let bpp = channels * bytes_per_sample;
    let stride = (width as usize) * bpp;
    let expected_raw = height as usize * (1 + stride);

    let raw = zlib_decompress(&idat, expected_raw)?;
    if raw.len() < expected_raw {
        return Err(Error::tool("truncated decompressed PNG scanlines"));
    }

    let mut prev_row = vec![0u8; stride];
    let mut cur_row = vec![0u8; stride];
    let mut rgba = Vec::with_capacity(pixels * 4);

    for y in 0..(height as usize) {
        let row_start = y * (1 + stride);
        let filter = raw[row_start];
        let src = &raw[row_start + 1..row_start + 1 + stride];
        for i in 0..stride {
            let a = if i >= bpp { cur_row[i - bpp] } else { 0 };
            let b = prev_row[i];
            let c = if i >= bpp { prev_row[i - bpp] } else { 0 };
            cur_row[i] = match filter {
                0 => src[i],
                1 => src[i].wrapping_add(a),
                2 => src[i].wrapping_add(b),
                3 => src[i].wrapping_add(((a as u16 + b as u16) >> 1) as u8),
                4 => src[i].wrapping_add(paeth(a, b, c)),
                _ => return Err(Error::tool("invalid PNG scanline filter")),
            };
        }

        let step = bpp;
        for x in 0..(width as usize) {
            let off = x * step;
            match (color_type, bit_depth) {
                (6, 8) => {
                    rgba.extend_from_slice(&cur_row[off..off + 4]);
                }
                (2, 8) => {
                    rgba.push(cur_row[off]);
                    rgba.push(cur_row[off + 1]);
                    rgba.push(cur_row[off + 2]);
                    rgba.push(255);
                }
                (0, 8) => {
                    let g = cur_row[off];
                    rgba.extend_from_slice(&[g, g, g, 255]);
                }
                (4, 8) => {
                    let g = cur_row[off];
                    let al = cur_row[off + 1];
                    rgba.extend_from_slice(&[g, g, g, al]);
                }
                (3, 8) => {
                    let idx = cur_row[off] as usize;
                    let [r, g, b] = palette.get(idx).copied().unwrap_or([0, 0, 0]);
                    let al = trns.get(idx).copied().unwrap_or(255);
                    rgba.extend_from_slice(&[r, g, b, al]);
                }
                (6, 16) => {
                    rgba.extend_from_slice(&[
                        cur_row[off],
                        cur_row[off + 2],
                        cur_row[off + 4],
                        cur_row[off + 6],
                    ]);
                }
                (2, 16) => {
                    rgba.extend_from_slice(&[
                        cur_row[off],
                        cur_row[off + 2],
                        cur_row[off + 4],
                        255,
                    ]);
                }
                (0, 16) => {
                    let g = cur_row[off];
                    rgba.extend_from_slice(&[g, g, g, 255]);
                }
                (4, 16) => {
                    rgba.extend_from_slice(&[
                        cur_row[off],
                        cur_row[off + 2],
                        cur_row[off + 2],
                        cur_row[off + 2],
                    ]);
                }
                _ => return Err(Error::tool("unsupported PNG pixel layout")),
            }
        }
        std::mem::swap(&mut prev_row, &mut cur_row);
    }

    Ok((width, height, rgba))
}

/// Encode an RGBA8 buffer (`width * height * 4` bytes) into a compact PNG byte vector.
pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|p| p.checked_mul(4))
        .ok_or_else(|| Error::invalid("PNG dimensions overflow"))?;
    if width == 0 || height == 0 || rgba.len() < expected {
        return Err(Error::invalid("invalid RGBA buffer length for PNG encode"));
    }

    // Check whether all pixels are opaque; RGB (3 bytes/px) shrinks screenshots ~25%.
    let opaque = rgba[..expected].chunks_exact(4).all(|px| px[3] == 255);
    let bpp = if opaque { 3usize } else { 4usize };
    let color_type = if opaque { 2u8 } else { 6u8 };
    let row_bytes = (width as usize) * bpp;

    let mut filtered = Vec::with_capacity((height as usize) * (1 + row_bytes));
    let mut cur = vec![0u8; row_bytes];
    for y in 0..(height as usize) {
        if opaque {
            let src_row = &rgba[y * (width as usize) * 4..(y + 1) * (width as usize) * 4];
            for (x, px) in src_row.chunks_exact(4).enumerate() {
                cur[x * 3] = px[0];
                cur[x * 3 + 1] = px[1];
                cur[x * 3 + 2] = px[2];
            }
        } else {
            let off = y * row_bytes;
            cur.copy_from_slice(&rgba[off..off + row_bytes]);
        }
        // Filter type 1 (Sub): turns flat UI spans into runs of zeroes for LZ77.
        filtered.push(1u8);
        for i in 0..row_bytes {
            let left = if i >= bpp { cur[i - bpp] } else { 0 };
            filtered.push(cur[i].wrapping_sub(left));
        }
    }

    let compressed = zlib_compress_fixed(&filtered);
    let mut out = Vec::with_capacity(64 + compressed.len());
    out.extend_from_slice(&PNG_SIG);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = color_type;
    write_png_chunk(&mut out, b"IHDR", &ihdr);
    write_png_chunk(&mut out, b"IDAT", &compressed);
    write_png_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

/// Encode a Win32 top-down 32-bit BGRA DIB buffer directly into a PNG file.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn write_bgra_png(path: &Path, width: u32, height: u32, bgra: &[u8]) -> Result<()> {
    let needed = (width as usize)
        .checked_mul(height as usize)
        .and_then(|p| p.checked_mul(4))
        .ok_or_else(|| Error::invalid("BGRA dimensions overflow"))?;
    if bgra.len() < needed {
        return Err(Error::invalid("BGRA buffer shorter than dimensions"));
    }
    let mut rgba = vec![0u8; needed];
    for (src, dst) in bgra[..needed].chunks_exact(4).zip(rgba.chunks_exact_mut(4)) {
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
        dst[3] = 255;
    }
    let png = encode_rgba_png(width, height, &rgba)?;
    std::fs::write(path, png)?;
    Ok(())
}

/// Crop `path` to rectangle `(rx, ry, rw, rh)` in pixel space (clamped safely to
/// image bounds) and overwrite `path` atomically.
pub fn crop_png_in_place(path: &Path, rx: i32, ry: i32, rw: u32, rh: u32) -> Result<(u32, u32)> {
    let bytes = std::fs::read(path)?;
    let (iw, ih, rgba) = decode_png_rgba(&bytes)?;
    if iw == 0 || ih == 0 {
        return Err(Error::tool("empty PNG image"));
    }
    let x0 = rx.max(0).min(iw.saturating_sub(1) as i32) as u32;
    let y0 = ry.max(0).min(ih.saturating_sub(1) as i32) as u32;
    let cw = rw.max(1).min(iw - x0);
    let ch = rh.max(1).min(ih - y0);
    if x0 == 0 && y0 == 0 && cw == iw && ch == ih {
        return Ok((iw, ih));
    }
    let mut sub = Vec::with_capacity((cw as usize) * (ch as usize) * 4);
    for y in y0..(y0 + ch) {
        let start = ((y as usize) * (iw as usize) + (x0 as usize)) * 4;
        let end = start + (cw as usize) * 4;
        sub.extend_from_slice(&rgba[start..end]);
    }
    let encoded = encode_rgba_png(cw, ch, &sub)?;
    write_atomic(path, &encoded)?;
    Ok((cw, ch))
}

/// Downscale `path` in-place via bilinear interpolation when its longest edge
/// exceeds `max_edge`, returning the final `(width, height)`.
pub fn downscale_png_in_place(path: &Path, max_edge: u32) -> Result<(u32, u32)> {
    let Some((iw, ih)) = super::png_dimensions(path) else {
        return Err(Error::tool("unreadable PNG header"));
    };
    if iw == 0 || ih == 0 || iw.max(ih) <= max_edge {
        return Ok((iw, ih));
    }
    let bytes = std::fs::read(path)?;
    let (iw, ih, rgba) = decode_png_rgba(&bytes)?;
    let ratio = (max_edge as f64) / (iw.max(ih) as f64);
    let tw = ((iw as f64) * ratio).round().max(1.0) as u32;
    let th = ((ih as f64) * ratio).round().max(1.0) as u32;

    let mut dst = vec![0u8; (tw as usize) * (th as usize) * 4];
    let sx_scale = (iw as f64) / (tw as f64);
    let sy_scale = (ih as f64) / (th as f64);
    let max_sx = iw.saturating_sub(1) as usize;
    let max_sy = ih.saturating_sub(1) as usize;
    let iw_usize = iw as usize;

    for dy in 0..(th as usize) {
        let fy = ((dy as f64 + 0.5) * sy_scale - 0.5).max(0.0);
        let y0 = (fy.floor() as usize).min(max_sy);
        let y1 = (y0 + 1).min(max_sy);
        let wy = fy - (y0 as f64);
        let wy0 = 1.0 - wy;
        for dx in 0..(tw as usize) {
            let fx = ((dx as f64 + 0.5) * sx_scale - 0.5).max(0.0);
            let x0 = (fx.floor() as usize).min(max_sx);
            let x1 = (x0 + 1).min(max_sx);
            let wx = fx - (x0 as f64);
            let wx0 = 1.0 - wx;

            let i00 = (y0 * iw_usize + x0) * 4;
            let i10 = (y0 * iw_usize + x1) * 4;
            let i01 = (y1 * iw_usize + x0) * 4;
            let i11 = (y1 * iw_usize + x1) * 4;
            let out_i = (dy * (tw as usize) + dx) * 4;

            for c in 0..4 {
                let v = (rgba[i00 + c] as f64) * wx0 * wy0
                    + (rgba[i10 + c] as f64) * wx * wy0
                    + (rgba[i01 + c] as f64) * wx0 * wy
                    + (rgba[i11 + c] as f64) * wx * wy;
                dst[out_i + c] = v.round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    let encoded = encode_rgba_png(tw, th, &dst)?;
    write_atomic(path, &encoded)?;
    Ok((tw, th))
}

fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension("png.tmp");
    std::fs::write(&tmp, data)?;
    if std::fs::rename(&tmp, path).is_err() {
        std::fs::write(path, data)?;
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(())
}

#[inline]
fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = (a as i32) + (b as i32) - (c as i32);
    let pa = (p - a as i32).abs();
    let pb = (p - b as i32).abs();
    let pc = (p - c as i32).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn write_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc = 0xFFFF_FFFFu32;
    for &b in kind.iter().chain(data.iter()) {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if (crc & 1) != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    out.extend_from_slice(&(!crc).to_be_bytes());
}

fn adler32(data: &[u8]) -> u32 {
    let mut s1: u32 = 1;
    let mut s2: u32 = 0;
    for chunk in data.chunks(5552) {
        for &b in chunk {
            s1 += b as u32;
            s2 += s1;
        }
        s1 %= 65521;
        s2 %= 65521;
    }
    (s2 << 16) | s1
}

// ---------------------------------------------------------------------------
// RFC 1950 (zlib) + RFC 1951 (DEFLATE) Compressor (LZ77 + Fixed Huffman)
// ---------------------------------------------------------------------------

struct BitWriter {
    buf: Vec<u8>,
    acc: u32,
    bits: u8,
}

impl BitWriter {
    fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
            acc: 0,
            bits: 0,
        }
    }

    #[inline]
    fn write_lsb(&mut self, val: u32, count: u8) {
        self.acc |= val << self.bits;
        self.bits += count;
        while self.bits >= 8 {
            self.buf.push((self.acc & 0xFF) as u8);
            self.acc >>= 8;
            self.bits -= 8;
        }
    }

    #[inline]
    fn write_huff_msb(&mut self, code: u16, len: u8) {
        let mut rev = 0u32;
        for i in 0..len {
            if (code & (1 << (len - 1 - i))) != 0 {
                rev |= 1 << i;
            }
        }
        self.write_lsb(rev, len);
    }

    #[inline]
    fn emit_fixed_lit(&mut self, sym: u16) {
        match sym {
            0..=143 => self.write_huff_msb(0x30 + sym, 8),
            144..=255 => self.write_huff_msb(0x190 + (sym - 144), 9),
            256..=279 => self.write_huff_msb(sym - 256, 7),
            _ => self.write_huff_msb(0xC0 + (sym - 280), 8),
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bits > 0 {
            self.buf.push((self.acc & 0xFF) as u8);
            self.acc = 0;
            self.bits = 0;
        }
        self.buf
    }
}

const LEN_BASES: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASES: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

fn zlib_compress_fixed(input: &[u8]) -> Vec<u8> {
    let mut bw = BitWriter::with_capacity(input.len() / 3 + 64);
    // Zlib header: CMF=0x78 (Deflate, 32K window), FLG=0x01 (check bits: 0x7801 % 31 == 0)
    bw.buf.push(0x78);
    bw.buf.push(0x01);

    // Single final Fixed-Huffman block: BFINAL=1, BTYPE=01 (fixed Huffman)
    bw.write_lsb(1, 1);
    bw.write_lsb(1, 2);

    const HASH_BITS: usize = 14;
    const HASH_SIZE: usize = 1 << HASH_BITS;
    let mut head = vec![usize::MAX; HASH_SIZE];
    let mut prev = vec![usize::MAX; 32768];
    let hash3 = |a: u8, b: u8, c: u8| -> usize {
        (((a as usize) << 10) ^ ((b as usize) << 5) ^ (c as usize)) & (HASH_SIZE - 1)
    };

    let mut i = 0usize;
    let n = input.len();
    while i < n {
        let mut best_len = 0usize;
        let mut best_dist = 0usize;
        if i + 3 <= n {
            let h = hash3(input[i], input[i + 1], input[i + 2]);
            let mut cand = head[h];
            head[h] = i;
            prev[i & 32767] = cand;
            let max_len = (n - i).min(258);
            let mut chain = 0;
            while cand != usize::MAX && i - cand <= 32768 && chain < 12 {
                if input[cand + best_len] == input[i + best_len]
                    && input[cand] == input[i]
                    && input[cand + 1] == input[i + 1]
                {
                    let mut l = 2;
                    while l < max_len && input[cand + l] == input[i + l] {
                        l += 1;
                    }
                    if l > best_len {
                        best_len = l;
                        best_dist = i - cand;
                        if best_len == max_len || best_len >= 64 {
                            break;
                        }
                    }
                }
                cand = prev[cand & 32767];
                chain += 1;
            }
        }
        if best_len >= 3 {
            emit_length_distance(&mut bw, best_len as u16, best_dist as u16);
            let step_end = (i + best_len).min(n);
            let mut k = i + 1;
            while k + 3 <= n && k < step_end {
                let h = hash3(input[k], input[k + 1], input[k + 2]);
                prev[k & 32767] = head[h];
                head[h] = k;
                k += 1;
            }
            i += best_len;
        } else {
            bw.emit_fixed_lit(input[i] as u16);
            i += 1;
        }
    }

    // End of block (256)
    bw.emit_fixed_lit(256);
    let mut out = bw.finish();
    out.extend_from_slice(&adler32(input).to_be_bytes());
    out
}

fn emit_length_distance(bw: &mut BitWriter, len: u16, dist: u16) {
    let mut l_idx = 0usize;
    for idx in (0..LEN_BASES.len()).rev() {
        if len >= LEN_BASES[idx] {
            l_idx = idx;
            break;
        }
    }
    bw.emit_fixed_lit(257 + l_idx as u16);
    let l_extra = LEN_EXTRA[l_idx];
    if l_extra > 0 {
        bw.write_lsb((len - LEN_BASES[l_idx]) as u32, l_extra);
    }

    let mut d_idx = 0usize;
    for idx in (0..DIST_BASES.len()).rev() {
        if dist >= DIST_BASES[idx] {
            d_idx = idx;
            break;
        }
    }
    bw.write_huff_msb(d_idx as u16, 5);
    let d_extra = DIST_EXTRA[d_idx];
    if d_extra > 0 {
        bw.write_lsb((dist - DIST_BASES[d_idx]) as u32, d_extra);
    }
}

// ---------------------------------------------------------------------------
// RFC 1950 (zlib) + RFC 1951 (DEFLATE) Decompressor
// ---------------------------------------------------------------------------

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    acc: u64,
    bits: u8,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            acc: 0,
            bits: 0,
        }
    }

    #[inline]
    fn ensure(&mut self, need: u8) -> Result<()> {
        while self.bits < need {
            if self.pos >= self.data.len() {
                return Err(Error::tool("unexpected EOF in DEFLATE stream"));
            }
            self.acc |= (self.data[self.pos] as u64) << self.bits;
            self.pos += 1;
            self.bits += 8;
        }
        Ok(())
    }

    #[inline]
    fn read_bits(&mut self, count: u8) -> Result<u32> {
        if count == 0 {
            return Ok(0);
        }
        self.ensure(count)?;
        let val = (self.acc & ((1u64 << count) - 1)) as u32;
        self.acc >>= count;
        self.bits -= count;
        Ok(val)
    }

    fn align_byte(&mut self) {
        let drop = self.bits & 7;
        self.acc >>= drop;
        self.bits -= drop;
    }

    fn read_u16_le(&mut self) -> Result<u16> {
        let lo = self.read_bits(8)? as u16;
        let hi = self.read_bits(8)? as u16;
        Ok(lo | (hi << 8))
    }
}

struct HuffTable {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl HuffTable {
    fn from_lengths(lengths: &[u8]) -> Result<Self> {
        let mut counts = [0u16; 16];
        for &l in lengths {
            if l as usize > 15 {
                return Err(Error::tool("invalid Huffman code length"));
            }
            if l > 0 {
                counts[l as usize] += 1;
            }
        }
        let mut offsets = [0u16; 16];
        let mut total = 0u16;
        for bits in 1..=15 {
            offsets[bits] = total;
            total = total.saturating_add(counts[bits]);
        }
        let mut symbols = vec![0u16; total as usize];
        for (sym, &l) in lengths.iter().enumerate() {
            if l > 0 {
                let idx = offsets[l as usize] as usize;
                offsets[l as usize] += 1;
                if idx < symbols.len() {
                    symbols[idx] = sym as u16;
                }
            }
        }
        Ok(Self { counts, symbols })
    }

    #[inline]
    fn decode(&self, br: &mut BitReader<'_>) -> Result<u16> {
        let mut code = 0i32;
        let mut first = 0i32;
        let mut index = 0i32;
        for len in 1..=15 {
            let bit = br.read_bits(1)? as i32;
            code |= bit;
            let count = self.counts[len] as i32;
            if code - count < first {
                let sym_idx = (index + (code - first)) as usize;
                return self
                    .symbols
                    .get(sym_idx)
                    .copied()
                    .ok_or_else(|| Error::tool("Huffman symbol out of bounds"));
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err(Error::tool("invalid Huffman code in DEFLATE stream"))
    }
}

fn fixed_tables() -> (HuffTable, HuffTable) {
    let mut lit = vec![0u8; 288];
    lit[0..=143].fill(8);
    lit[144..=255].fill(9);
    lit[256..=279].fill(7);
    lit[280..=287].fill(8);
    let dist = vec![5u8; 32];
    (
        HuffTable::from_lengths(&lit).expect("valid fixed lit table"),
        HuffTable::from_lengths(&dist).expect("valid fixed dist table"),
    )
}

fn read_dynamic_tables(br: &mut BitReader<'_>) -> Result<(HuffTable, HuffTable)> {
    let hlit = br.read_bits(5)? as usize + 257;
    let hdist = br.read_bits(5)? as usize + 1;
    let hclen = br.read_bits(4)? as usize + 4;
    const ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];
    let mut cl_lens = [0u8; 19];
    for i in 0..hclen {
        cl_lens[ORDER[i]] = br.read_bits(3)? as u8;
    }
    let cl_table = HuffTable::from_lengths(&cl_lens)?;
    let total = hlit + hdist;
    let mut lengths = Vec::with_capacity(total);
    while lengths.len() < total {
        let sym = cl_table.decode(br)?;
        match sym {
            0..=15 => lengths.push(sym as u8),
            16 => {
                let prev = *lengths
                    .last()
                    .ok_or_else(|| Error::tool("repeat code at start of Huffman table"))?;
                let rep = br.read_bits(2)? as usize + 3;
                lengths.resize((lengths.len() + rep).min(total), prev);
            }
            17 => {
                let rep = br.read_bits(3)? as usize + 3;
                lengths.resize((lengths.len() + rep).min(total), 0);
            }
            18 => {
                let rep = br.read_bits(7)? as usize + 11;
                lengths.resize((lengths.len() + rep).min(total), 0);
            }
            _ => return Err(Error::tool("invalid code-length symbol")),
        }
    }
    let lit_table = HuffTable::from_lengths(&lengths[..hlit])?;
    let dist_table = HuffTable::from_lengths(&lengths[hlit..])?;
    Ok((lit_table, dist_table))
}

fn zlib_decompress(zlib_data: &[u8], max_out: usize) -> Result<Vec<u8>> {
    if zlib_data.len() < 6 {
        return Err(Error::tool("zlib stream too short"));
    }
    let cmf = zlib_data[0];
    let flg = zlib_data[1];
    if (cmf & 0x0F) != 8 || !((cmf as u16) << 8 | flg as u16).is_multiple_of(31) {
        return Err(Error::tool("invalid zlib header"));
    }
    let start = if (flg & 0x20) != 0 { 6 } else { 2 };
    if zlib_data.len() <= start {
        return Err(Error::tool("empty zlib body"));
    }
    let cap = max_out.saturating_add(4096);
    let mut out = Vec::with_capacity(max_out.min(16 * 1024 * 1024));
    let mut br = BitReader::new(&zlib_data[start..]);

    loop {
        let bfinal = br.read_bits(1)?;
        let btype = br.read_bits(2)?;
        match btype {
            0 => {
                br.align_byte();
                let len = br.read_u16_le()? as usize;
                let nlen = br.read_u16_le()?;
                if (len as u16) != !nlen {
                    return Err(Error::tool("stored DEFLATE block length mismatch"));
                }
                if out.len().saturating_add(len) > cap {
                    return Err(Error::tool("DEFLATE output exceeded expected image size"));
                }
                for _ in 0..len {
                    out.push(br.read_bits(8)? as u8);
                }
            }
            1 | 2 => {
                let (lit_table, dist_table) = if btype == 1 {
                    fixed_tables()
                } else {
                    read_dynamic_tables(&mut br)?
                };
                loop {
                    let sym = lit_table.decode(&mut br)?;
                    if sym < 256 {
                        if out.len() >= cap {
                            return Err(Error::tool("DEFLATE output exceeded expected image size"));
                        }
                        out.push(sym as u8);
                    } else if sym == 256 {
                        break;
                    } else {
                        let l_idx = (sym as usize).saturating_sub(257);
                        if l_idx >= LEN_BASES.len() {
                            return Err(Error::tool("invalid DEFLATE length symbol"));
                        }
                        let length =
                            LEN_BASES[l_idx] as usize + br.read_bits(LEN_EXTRA[l_idx])? as usize;
                        let d_sym = dist_table.decode(&mut br)? as usize;
                        if d_sym >= DIST_BASES.len() {
                            return Err(Error::tool("invalid DEFLATE distance symbol"));
                        }
                        let dist =
                            DIST_BASES[d_sym] as usize + br.read_bits(DIST_EXTRA[d_sym])? as usize;
                        if dist == 0 || dist > out.len() {
                            return Err(Error::tool("DEFLATE back-reference before start"));
                        }
                        if out.len().saturating_add(length) > cap {
                            return Err(Error::tool("DEFLATE output exceeded expected image size"));
                        }
                        for _ in 0..length {
                            let b = out[out.len() - dist];
                            out.push(b);
                        }
                    }
                }
            }
            _ => return Err(Error::tool("reserved DEFLATE block type 3")),
        }
        if bfinal == 1 {
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pure_rust_png_encode_decode_crop_and_downscale_roundtrip_accurately() {
        let w = 1600u32;
        let h = 900u32;
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                if (200..600).contains(&x) && (100..400).contains(&y) {
                    rgba[idx] = 220;
                    rgba[idx + 1] = 40;
                    rgba[idx + 2] = 60;
                    rgba[idx + 3] = 255;
                } else {
                    rgba[idx] = 24;
                    rgba[idx + 1] = 28;
                    rgba[idx + 2] = 36;
                    rgba[idx + 3] = 255;
                }
            }
        }
        let png = encode_rgba_png(w, h, &rgba).expect("encode PNG");
        assert!(
            png.len() < 120_000,
            "Sub-filter + LZ77 should compress 1600x900 UI canvas tightly (got {} bytes)",
            png.len()
        );
        let (dw, dh, decoded) = decode_png_rgba(&png).expect("decode PNG");
        assert_eq!((dw, dh), (w, h));
        assert_eq!(decoded, rgba, "pixel-exact lossless roundtrip");

        let path = std::env::temp_dir().join(format!(
            "rune-pure-png-test-{}-{}.png",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::write(&path, &png).unwrap();

        let (sw, sh) = downscale_png_in_place(&path, 1280).expect("downscale 1600x900 -> 1280x720");
        assert_eq!((sw, sh), (1280, 720));
        assert_eq!(super::super::png_dimensions(&path), Some((1280, 720)));

        let (cw, ch) = crop_png_in_place(&path, 160, 80, 320, 240).expect("crop in place");
        assert_eq!((cw, ch), (320, 240));
        let (_, _, cropped_px) = decode_png_rgba(&std::fs::read(&path).unwrap()).unwrap();
        // Inside the red box (originally 200..600, 100..400 -> scaled 0.8 = 160..480, 80..320)
        let center_idx = ((100 * 320 + 100) * 4) as usize;
        assert_eq!(cropped_px[center_idx], 220);
        assert_eq!(cropped_px[center_idx + 1], 40);
        assert_eq!(cropped_px[center_idx + 2], 60);
        let _ = std::fs::remove_file(&path);
    }
}
