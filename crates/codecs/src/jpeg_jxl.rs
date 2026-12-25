//! A JPEG repacked as JPEG XL without loss (JPEG XL part 2's JPEG bitstream reconstruction): the picture's own coefficients in a
//! better entropy code, about a fifth smaller, and the JPEG can be put together again byte for byte ([`jxl_to_jpeg`]).
//!
//! The transcoder (`jixel`) keeps the JPEG's Exif only inside the reconstruction data, where no reader looks, and says nothing
//! about its orientation, so a photo taken with the camera turned would show lying down. Both are put where the format has a
//! place for them here: an `Exif` box, and the orientation in the codestream's image header. The XMP packet has a box already (the
//! JPEG is put together with it), but after the picture, where a reader that stops at the picture's end never gets: every box
//! goes before the picture here.

use crate::{Error, Format, Result};

const F: Format = Format::Jxl;

fn bad(what: impl std::fmt::Display) -> Error {
    Error::Encode(format!("JPEG as JPEG XL: {what}"))
}

/// `jpeg` as a JPEG XL file holding the same picture, coefficient for coefficient, and everything needed to write the JPEG again.
/// `exif`: the JPEG's Exif block (TIFF-structured) for the file's `Exif` box, `xmp` a packet for the `xml ` box where the
/// JPEG has none of its own, `orientation` its orientation, 1 to 8. The result has been read back: it gives `jpeg` again, byte for byte.
#[cfg(not(target_arch = "wasm32"))]
pub fn jpeg_to_jxl(jpeg: &[u8], exif: Option<&[u8]>, xmp: Option<&str>, orientation: u16) -> Result<Vec<u8>> {
    let made = jixel::encode_jpeg_lossless(jpeg).map_err(|e| bad(format!("{e:?}")))?;
    let boxes = boxes(&made).ok_or_else(|| bad("the encoder wrote no JPEG XL file"))?;
    let codestream = boxes.iter().find(|(k, _)| k == b"jxlc").map(|(_, b)| *b).ok_or_else(|| bad("the encoder wrote no picture"))?;
    let turned = if (2..=8).contains(&orientation) { with_orientation(codestream, orientation)? } else { vec![codestream.to_vec()] };
    let xmp = xmp.filter(|_| !boxes.iter().any(|(k, _)| k == b"xml "));
    let mut failed = bad("nothing was written");
    for picture in turned {
        let mut out = Vec::with_capacity(made.len() + exif.map_or(0, <[u8]>::len) + 64);
        for (kind, body) in boxes.iter().filter(|(k, _)| k != b"jxlc") {
            push_box(&mut out, kind, body)?;
        }
        if let Some(exif) = exif {
            // (four bytes say where the TIFF header starts after them)
            push_box(&mut out, b"Exif", &[&[0; 4], exif].concat())?;
        }
        if let Some(xmp) = xmp {
            push_box(&mut out, b"xml ", xmp.as_bytes())?;
        }
        push_box(&mut out, b"jxlc", &picture)?;
        match jxl_to_jpeg(&out) {
            Ok(back) if back == jpeg => return Ok(out),
            Ok(_) => failed = bad("it doesn't give the same JPEG again"),
            Err(e) => failed = e,
        }
    }
    Err(failed)
}

/// Not built for the web (the encoder isn't).
#[cfg(target_arch = "wasm32")]
pub fn jpeg_to_jxl(_: &[u8], _: Option<&[u8]>, _: Option<&str>, _: u16) -> Result<Vec<u8>> {
    Err(bad("not available in this build"))
}

/// The JPEG a JPEG XL made by [`jpeg_to_jxl`] (or any encoder that keeps the reconstruction data) was made from, byte for byte. An
/// error for any other JPEG XL.
pub fn jxl_to_jpeg(jxl: &[u8]) -> Result<Vec<u8>> {
    let open = |bytes: &[u8]| -> std::result::Result<Vec<u8>, String> {
        let image = jxl_oxide::JxlImage::builder().read(std::io::Cursor::new(bytes)).map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        image.reconstruct_jpeg(&mut out).map_err(|e| e.to_string())?;
        Ok(out)
    };
    // (a panic inside the decoder is this file's failure)
    std::panic::catch_unwind(|| open(jxl)).unwrap_or_else(|_| Err("decoder panicked".into())).map_err(|e| Error::Malformed(F, e))
}

/// The boxes of an ISO base media file: kind and body.
#[cfg(not(target_arch = "wasm32"))]
fn boxes(file: &[u8]) -> Option<Vec<([u8; 4], &[u8])>> {
    let (mut out, mut rest) = (Vec::new(), file);
    while !rest.is_empty() {
        let size = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
        let kind: [u8; 4] = rest.get(4..8)?.try_into().ok()?;
        out.push((kind, rest.get(8..size)?));
        rest = rest.get(size..)?;
    }
    Some(out)
}

#[cfg(not(target_arch = "wasm32"))]
fn push_box(out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) -> Result<()> {
    let size = u32::try_from(body.len().saturating_add(8)).map_err(|_| bad("too large"))?;
    out.extend_from_slice(&size.to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    Ok(())
}

/// The bits of `bytes`, least significant first (JPEG XL's order).
#[cfg(not(target_arch = "wasm32"))]
fn bit(bytes: &[u8], at: usize) -> Option<bool> {
    bytes.get(at / 8).map(|b| b >> (at % 8) & 1 == 1)
}

/// `n` bits at `at`, and `at` moved past them.
#[cfg(not(target_arch = "wasm32"))]
fn bits(bytes: &[u8], at: &mut usize, n: usize) -> Option<u32> {
    let mut v = 0;
    for i in 0..n {
        v |= u32::from(bit(bytes, *at + i)?) << i;
    }
    *at += n;
    Some(v)
}

/// Where the image metadata's `extra_fields` flag is and where its colour encoding ends, in bits from the start of a codestream
/// (ISO/IEC 18181-1: the signature, `SizeHeader`, then `ImageMetadata`). `None` when the metadata is all default, already has extra
/// fields or isn't what the transcoder writes.
#[cfg(not(target_arch = "wasm32"))]
fn metadata_at(codestream: &[u8]) -> Option<(usize, usize)> {
    if codestream.get(..2)? != [0xFF, 0x0A] {
        return None;
    }
    let mut at = 16;
    let size = |at: &mut usize| -> Option<u32> {
        let n = [9, 13, 18, 30].get(bits(codestream, at, 2)? as usize).copied()?;
        bits(codestream, at, n)
    };
    let small = bits(codestream, &mut at, 1)? == 1;
    if small {
        bits(codestream, &mut at, 5)?;
    } else {
        size(&mut at)?;
    }
    // (a ratio of 0: the width is written too)
    if bits(codestream, &mut at, 3)? == 0 {
        if small {
            bits(codestream, &mut at, 5)?;
        } else {
            size(&mut at)?;
        }
    }
    let all_default = bits(codestream, &mut at, 1)? == 1;
    let flag = at;
    if all_default || bits(codestream, &mut at, 1)? == 1 {
        return None;
    }
    // integer samples of 8 bits, no extra channels, not XYB (one flag of any value, on 16-bit buffers, between them)
    let (float, depth) = (bits(codestream, &mut at, 1)?, bits(codestream, &mut at, 2)?);
    bits(codestream, &mut at, 1)?;
    let (extra, xyb) = (bits(codestream, &mut at, 2)?, bits(codestream, &mut at, 1)?);
    if [float, depth, extra, xyb] != [0; 4] {
        return None;
    }
    // the colour encoding: the default (sRGB), or a profile and the kind of colours it has
    if bits(codestream, &mut at, 1)? == 0 {
        let (profile, kind) = (bits(codestream, &mut at, 1)?, bits(codestream, &mut at, 2)?);
        if profile != 1 || kind > 1 {
            return None;
        }
    }
    Some((flag, at))
}

/// `codestream` saying the picture is shown turned by `orientation` (2 to 8). Its image header grows by seven bits, and the frames
/// after it start on a whole byte: how many bits of the header's last byte are padding can't be told without decoding the colour
/// profile in it, so there may be two candidates, and the one that decodes is right.
#[cfg(not(target_arch = "wasm32"))]
fn with_orientation(codestream: &[u8], orientation: u16) -> Result<Vec<Vec<u8>>> {
    let (flag, colour) = metadata_at(codestream).ok_or_else(|| bad("an image header this can't turn"))?;
    let frame = jxl_oxide::JxlImage::builder()
        .read(std::io::Cursor::new(codestream))
        .map_err(bad)?
        .frame_offset(0)
        .filter(|f| *f * 8 >= colour && *f <= codestream.len())
        .ok_or_else(|| bad("no picture in it"))?;
    let (head, pictures) = codestream.split_at(frame);
    let mut wide: Vec<bool> = Vec::with_capacity(head.len() * 8 + 8);
    for at in 0..head.len() * 8 {
        if at == colour {
            // the tone mapping a header with extra fields has: the default
            wide.push(true);
        }
        if at == flag {
            // extra fields: the orientation less one, then no intrinsic size, no preview, no animation
            let turn = orientation.saturating_sub(1);
            wide.extend([true, turn & 1 != 0, turn & 2 != 0, turn & 4 != 0, false, false, false]);
        } else {
            wide.push(bit(head, at).unwrap_or_default());
        }
    }
    let mut head: Vec<u8> = wide.chunks(8).map(|c| c.iter().enumerate().fold(0u8, |v, (i, b)| v | u8::from(*b) << i)).collect();
    let mut out = vec![[&head, pictures].concat()];
    if head.last() == Some(&0) {
        head.pop();
        out.push([&head, pictures].concat());
    }
    Ok(out)
}
