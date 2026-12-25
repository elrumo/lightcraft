//! How many pictures a CR3 holds: Canon's raw burst mode writes a whole burst into one file (a roll, `CSI_0001.CR3`), of which the
//! decoder gives the first. Whoever makes another file of a raw must know, or the rest would be gone.

/// Boxes looked at in all, and levels of boxes in boxes.
const MAX_BOXES: usize = 4096;
const MAX_DEPTH: usize = 8;

/// The most pictures any track of the CR3 `bytes` holds (its sample count): 1 for a photo, more for a roll. 0 for what is no CR3.
pub fn cr3_pictures(bytes: &[u8]) -> u32 {
    let mut left = MAX_BOXES;
    if bytes.get(4..8) == Some(b"ftyp") { most_samples(bytes, 0, &mut left) } else { 0 }
}

fn most_samples(bytes: &[u8], depth: usize, left: &mut usize) -> u32 {
    let (mut most, mut rest) = (0, bytes);
    while depth < MAX_DEPTH && *left > 0 {
        *left -= 1;
        let be32 = |at: usize| rest.get(at..at + 4).and_then(|b| b.try_into().ok()).map(u32::from_be_bytes);
        let (Some(short), Some(kind)) = (be32(0), rest.get(4..8)) else { break };
        let (head, size) = match short {
            0 => (8, rest.len() as u64),
            1 => (16, u64::from(be32(8).unwrap_or(0)) << 32 | u64::from(be32(12).unwrap_or(0))),
            n => (8, u64::from(n)),
        };
        let Some(body) = usize::try_from(size).ok().and_then(|size| rest.get(head..size)) else { break };
        match kind {
            b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" => most = most.max(most_samples(body, depth + 1, left)),
            // version and flags, one size for all, how many
            b"stsz" => most = most.max(body.get(8..12).and_then(|b| b.try_into().ok()).map_or(0, u32::from_be_bytes)),
            _ => {}
        }
        rest = rest.get(head + body.len()..).unwrap_or_default();
    }
    most
}

#[cfg(test)]
mod tests {
    use super::cr3_pictures;

    fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        [&(body.len() as u32 + 8).to_be_bytes()[..], kind, body].concat()
    }

    fn file(counts: &[u32]) -> Vec<u8> {
        let tracks: Vec<u8> = counts
            .iter()
            .flat_map(|n| {
                let stsz = boxed(b"stsz", &[&[0; 8][..], &n.to_be_bytes()].concat());
                boxed(b"trak", &boxed(b"mdia", &boxed(b"minf", &boxed(b"stbl", &stsz))))
            })
            .collect();
        [boxed(b"ftyp", b"crx \0\0\0\x01"), boxed(b"moov", &tracks), boxed(b"mdat", &[7; 64])].concat()
    }

    #[test]
    fn a_roll_says_how_many_pictures_it_holds() {
        assert_eq!(cr3_pictures(&file(&[1, 1, 1])), 1);
        assert_eq!(cr3_pictures(&file(&[1, 70, 70])), 70);
        assert_eq!(cr3_pictures(b"II*\0 a TIFF"), 0);
        let whole = file(&[3]);
        for cut in 0..whole.len() {
            assert!(cr3_pictures(&whole[..cut]) <= 3);
        }
        // a box in itself, and sizes past the end
        assert_eq!(cr3_pictures(&[boxed(b"ftyp", b""), vec![0xFF; 40]].concat()), 0);
        let mut deep = boxed(b"stsz", &[0; 12]);
        for _ in 0..40 {
            deep = boxed(b"moov", &deep);
        }
        assert_eq!(cr3_pictures(&[boxed(b"ftyp", b""), deep].concat()), 0);
    }
}
