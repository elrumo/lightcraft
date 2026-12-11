//! The queue of changes waiting for the server is written a line a save, not whole for each change (HB-629).

use lightcraft_catalog::sync::Outbox;

use super::*;
use crate::cloud_sync::QUEUE;

fn queue_len(dir: &Path) -> u64 {
    std::fs::metadata(dir.join(QUEUE)).map_or(0, |m| m.len())
}

fn rate(a: &mut Session, id: PhotoId, rating: u8) {
    a.selection = crate::Selection::single(id);
    a.execute("photo.rate", &json!({"rating": rating})).unwrap();
}

/// Thousands of changes waiting for the server (photos added with the server away, then rated one at a time): each
/// change appends its line to the queue's file, a few hundred bytes with 3,000 changes waiting as with none, where each
/// wrote every change waiting again (a phone's queue reached 669 MB, HB-627). The time per change is printed
/// (`--nocapture`).
#[test]
fn a_change_appends_a_line_however_many_wait() {
    const N: usize = 1500;
    let mut f = Fake::new();
    let (mut a, root, ids) = first_device("queue-lines", &mut f);
    let dir = root.join("a");
    f.down = true;
    let base = (**a.catalog.photo(ids[0]).unwrap()).clone();
    let mut added = Vec::with_capacity(N);
    for _ in 0..N {
        let mut p = base.clone();
        p.id = a.catalog.alloc_photo_id();
        added.push(p.id);
        a.apply_system(Op::AddPhoto { photo: Box::new(p) }).unwrap();
    }
    a.persist().unwrap();
    assert_eq!(a.sync_state().unwrap().outbox.len(), N);
    let (mut lines, mut wholes, mut grew) = (0u64, 0, 0u64);
    let mut times = Vec::with_capacity(N);
    for (i, id) in added.iter().enumerate() {
        let before = queue_len(&dir);
        let t = std::time::Instant::now();
        rate(&mut a, *id, (i % 5 + 1) as u8);
        times.push(t.elapsed());
        match queue_len(&dir).checked_sub(before) {
            Some(n @ 1..=1024) => {
                lines += 1;
                grew += n;
            }
            _ => wholes += 1,
        }
    }
    let queue = a.sync_state().unwrap().outbox.clone();
    assert_eq!(queue.len(), 2 * N);
    let mut whole = Vec::new();
    let t = std::time::Instant::now();
    queue.clone().write_whole(&mut whole).unwrap();
    let encode_whole = t.elapsed();
    let per = |ts: &[std::time::Duration]| ts.iter().sum::<std::time::Duration>() / ts.len().max(1) as u32;
    eprintln!(
        "HB-629: {N} photos waiting, then {N} ratings: {:?} a change for the first 100, {:?} for the last 100 ({} changes \
         waiting); the queue's file grew {} bytes a change; written whole, as every change did before, it is {} bytes and \
         takes {encode_whole:?} to encode",
        per(&times[..100]),
        per(&times[N - 100..]),
        2 * N,
        grew / lines.max(1),
        whole.len(),
    );
    assert_eq!(wholes, 0, "every change appended its line");
    assert!(grew / lines < 512 && (grew / lines) * 100 < whole.len() as u64, "{grew} bytes for {lines} changes");
    // read back after a restart, it is the same queue, and it all reaches the server
    drop(a);
    let mut a = open(&dir);
    assert!(a.sync_state().unwrap().outbox == queue, "the queue read back");
    f.down = false;
    let st = sync(&mut a, &mut f);
    assert_eq!(st["state"], "idle", "{st}");
    assert_eq!(f.core.catalog().photo(added[7]).unwrap().rating, 3);
    assert_eq!(f.core.catalog().len(), N + 2);
    let _ = std::fs::remove_dir_all(&root);
}

/// A save of the queue cut short (a crash, a full disk) leaves its line unfinished: the library opens with the
/// changes saved before it, and the next save writes the queue whole, so no line ever goes after the unfinished one.
#[test]
fn a_queue_save_cut_short_keeps_the_changes_before_it() {
    let mut f = Fake::new();
    let (mut a, root, ids) = first_device("queue-cut", &mut f);
    let dir = root.join("a");
    f.down = true;
    rate(&mut a, ids[0], 2);
    let before = a.sync_state().unwrap().outbox.clone();
    let len = queue_len(&dir) as usize;
    rate(&mut a, ids[1], 4);
    drop(a);
    let bytes = std::fs::read(dir.join(QUEUE)).unwrap();
    assert!(bytes.len() > len + 1, "a line appended");
    // (each time another rating: the photo has the last one)
    for (cut, rating) in [(len + 1, 5), ((len + bytes.len()) / 2, 1), (bytes.len() - 1, 3)] {
        std::fs::write(dir.join(QUEUE), &bytes[..cut]).unwrap();
        let mut a = open(&dir);
        assert!(a.sync_state().unwrap().outbox == before, "cut at {cut} of {}: the changes saved before it", bytes.len());
        rate(&mut a, ids[1], rating);
        drop(a);
        // written whole over the unfinished line (by the rating's save or one at open), lines after it read back: a
        // line appended after the unfinished one would join it into one that doesn't parse
        let now = std::fs::read(dir.join(QUEUE)).unwrap();
        assert!(!now.starts_with(&bytes[..cut]) && now.ends_with(b"\n"), "cut at {cut}: written whole");
        let (queue, first) = Outbox::read_file(&now).unwrap();
        assert!(first.is_some(), "cut at {cut}: whole first line");
        assert_eq!(queue.len(), 2);
    }
    let mut a = open(&dir);
    f.down = false;
    let st = sync(&mut a, &mut f);
    assert_eq!(st["state"], "idle", "{st}");
    assert_eq!((f.core.catalog().photo(ids[0]).unwrap().rating, f.core.catalog().photo(ids[1]).unwrap().rating), (2, 3));
    let _ = std::fs::remove_dir_all(&root);
}
