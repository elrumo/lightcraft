//! Moving a camera's maker note into another file.
//!
//! A maker note (Exif tag 37500) is mostly an IFD of its own, whose larger values lie further on in the note and are found by their
//! offset. Some makers count that offset from the note's own start, and the note can go anywhere; Canon, Sony, Panasonic and older
//! Nikon, Olympus and Pentax notes count it from the start of the *file*, so a copy at another place points at whatever lies
//! there. [`rebase`] moves those offsets along with the note. The dialects are those of [`craft_tiff::makernote`], which reads them.

use craft_tiff::ByteOrder;

/// Most entries read of a note (cameras write a few hundred at most).
const MAX_ENTRIES: usize = 2048;

/// Where a note's IFD starts and how its values are found, for a note whose offsets count from the enclosing TIFF header. `None`: they
/// don't (the note moves as it is), or it is no note we know.
fn header_based(note: &[u8], order: ByteOrder) -> Option<(usize, ByteOrder)> {
    let own = |at: usize| match note.get(at..at.checked_add(2)?) {
        Some(b"II") => Some(ByteOrder::Little),
        Some(b"MM") => Some(ByteOrder::Big),
        _ => None,
    };
    if note.starts_with(b"Nikon\0") {
        // (type 1 only: a type 2 or 3 note holds a TIFF header of its own)
        return (note.get(6) == Some(&1)).then_some((8, order));
    }
    let self_contained: [&[u8]; 6] = [b"FUJIFILM", b"GENERALE", b"OLYMPUS\0", b"OM SYSTEM\0", b"PENTAX \0", b"Apple iOS\0"];
    if self_contained.iter().any(|p| note.starts_with(p)) {
        return None;
    }
    let old: [&[u8]; 5] = [b"OLYMP\0", b"EPSON\0", b"MINOL\0", b"CAMER\0", b"SANYO\0"];
    if old.iter().any(|p| note.starts_with(p)) {
        return Some((8, order));
    }
    if note.starts_with(b"Panasonic\0") || note.starts_with(b"SONY") || note.starts_with(b"VHAB     \0") {
        return Some((12, order));
    }
    if note.starts_with(b"AOC\0") {
        return Some((6, own(4).unwrap_or(order)));
    }
    Some((0, order))
}

/// Bytes of one value of a TIFF field type (0: no such type).
fn type_size(kind: u16) -> usize {
    match kind {
        1 | 2 | 6 | 7 => 1,
        3 | 8 => 2,
        4 | 9 | 11 | 13 => 4,
        5 | 10 | 12 => 8,
        _ => 0,
    }
}

/// Whether the reader of `note` takes its byte order from the enclosing file, whose order must then be the source's.
pub(crate) fn needs_order(note: &[u8]) -> bool {
    header_based(note, ByteOrder::Little).is_some() && !note.starts_with(b"AOC\0")
}

/// Rewrite the value offsets of `note`, which lay at `from` in its old file and lies at `to` in the new one. A value that lay outside
/// the note did not come along: its entry is emptied (count 0), so no reader takes other bytes for it. A note that is not an IFD, or
/// counts its offsets from its own start, is left as it is.
pub(crate) fn rebase(note: &mut [u8], from: u64, to: u64, order: ByteOrder) {
    let Some((ifd, order)) = header_based(note, order) else { return };
    let Some(count) = order.read_u16(note, ifd).map(usize::from) else { return };
    let table = |i: usize| ifd + 2 + 12 * i;
    if count == 0 || count > MAX_ENTRIES || table(count) > note.len() {
        return;
    }
    // an opaque note (not an IFD) must not have bytes changed: every entry has to have a type TIFF knows
    if !(0..count).all(|i| order.read_u16(note, table(i) + 2).is_some_and(|k| type_size(k) != 0)) {
        return;
    }
    for i in 0..count {
        let at = table(i);
        let (Some(kind), Some(n), Some(old)) = (order.read_u16(note, at + 2), order.read_u32(note, at + 4), order.read_u32(note, at + 8)) else {
            return;
        };
        let size = u64::from(n) * type_size(kind) as u64;
        if size <= 4 {
            continue;
        }
        let inside = u64::from(old).checked_sub(from).filter(|rel| rel.saturating_add(size) <= note.len() as u64);
        let moved = inside.and_then(|rel| u32::try_from(rel.saturating_add(to)).ok());
        let mut fields = Vec::with_capacity(8);
        order.put_u32(&mut fields, if moved.is_some() { n } else { 0 });
        order.put_u32(&mut fields, moved.unwrap_or(0));
        if let Some(slot) = note.get_mut(at + 4..at + 12) {
            slot.copy_from_slice(&fields);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A note of `head`, then an IFD of an inline SHORT, eight LONGs at `base` + their place and a string that lies outside the note.
    fn note(head: &[u8], order: ByteOrder, base: u32) -> Vec<u8> {
        let mut v = head.to_vec();
        order.put_u16(&mut v, 3);
        let mut entry = |tag: u16, kind: u16, count: u32, value: u32| {
            order.put_u16(&mut v, tag);
            order.put_u16(&mut v, kind);
            order.put_u32(&mut v, count);
            order.put_u32(&mut v, value);
        };
        let data = (head.len() + 2 + 36) as u32;
        // (a SHORT lies in the first two bytes of its field, in either order)
        entry(1, 3, 1, if order == ByteOrder::Big { 7 << 16 } else { 7 });
        entry(2, 4, 8, base + data);
        entry(3, 2, 40, base + 100_000);
        for n in 0..8 {
            order.put_u32(&mut v, 1000 + n);
        }
        v
    }

    #[test]
    fn offsets_counted_from_the_file_move_with_the_note() {
        for (head, order) in [
            (b"".as_slice(), ByteOrder::Little),
            (b"SONY DSC \0\0\0", ByteOrder::Little),
            (b"Panasonic\0\0\0", ByteOrder::Little),
            (b"OLYMP\0\x01\0", ByteOrder::Big),
            (b"AOC\0MM", ByteOrder::Big),
        ] {
            let mut moved = note(head, order, 5000);
            rebase(&mut moved, 5000, 777, order);
            let mut file = vec![0u8; 777];
            file.extend_from_slice(&moved);
            let read = craft_tiff::makernote::parse_makernote(&file, 777, moved.len() as u64, order, "").expect("an IFD");
            assert_eq!(read.ifd.u32(1), Some(7), "{head:?}");
            assert_eq!(read.ifd.f64s(2), Some((1000..1008).map(f64::from).collect()), "{head:?}");
            assert_eq!(read.ifd.string(3).unwrap_or_default(), "", "what lay outside the note did not come along");
        }
    }

    #[test]
    fn a_note_that_carries_its_own_offsets_and_an_opaque_one_are_left_alone() {
        for head in [b"FUJIFILM\x0c\0\0\0".as_slice(), b"OLYMPUS\0II\x03\0", b"PENTAX \0II", b"Apple iOS\0\0\x01MM"] {
            let want = note(head, ByteOrder::Little, 0);
            let mut got = want.clone();
            rebase(&mut got, 5000, 777, ByteOrder::Little);
            assert_eq!(got, want);
            assert!(!needs_order(&got));
        }
        let opaque: Vec<u8> = (0..300u32).map(|i| (i * 7) as u8).collect();
        let mut got = opaque.clone();
        rebase(&mut got, 0, 777, ByteOrder::Big);
        assert_eq!(got, opaque);
        for len in 0..80 {
            let mut short = note(b"", ByteOrder::Little, 5000);
            short.truncate(len);
            rebase(&mut short, 5000, u64::MAX, ByteOrder::Little);
        }
    }
}
