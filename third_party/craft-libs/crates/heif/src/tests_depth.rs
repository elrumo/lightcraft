//! Depth maps (an iPhone Portrait photo's auxiliary image) read from synthetic files, and which way up they come back.

use crate::testdata::{Prop, Spec, build};
use crate::{DepthImage, Options, depth, gain_map};

fn grey(x: u32, y: u32) -> [u16; 3] {
    let v = (60 + x + y) as u16;
    [v, 128, 128]
}

/// A map that says where each of its samples was stored.
fn place(x: u32, y: u32) -> u16 {
    (x + y * 7) as u16
}

/// The depth of a picture stored `picture` with `turn`, whose map is stored `map` with properties of its own.
fn read(picture: (u32, u32), turn: Vec<Prop>, map: (u32, u32), own: Vec<Prop>) -> DepthImage {
    let bytes = build(&Spec { props: turn, depth: Some(&place), depth_size: map, map_props: own, ..Spec::new(picture.0, picture.1, &grey) });
    depth(&bytes, &Options::default()).unwrap().unwrap()
}

/// The sample stored at the top left of the map, by where it was stored.
fn corner(d: &DepthImage) -> u16 {
    d.data[0]
}

/// A selfie as an iPhone whose front sensor stands upright seems to store it: the picture lying down and turned a
/// quarter clockwise, its depth upright and not turned. Turned like the picture, the depth lay on its side.
#[test]
fn a_map_stored_upright_beside_a_turned_picture_stays_upright() {
    for own in [vec![Prop::Irot(0)], vec![]] {
        let d = read((64, 48), vec![Prop::Irot(3)], (24, 32), own.clone());
        assert_eq!((d.width, d.height), (24, 32), "{own:?}");
        assert!(d.data.iter().enumerate().all(|(i, v)| *v == place(i as u32 % 24, i as u32 / 24)), "{own:?}");
    }
    // the gain map of such a photo is read the same way
    let bytes = build(&Spec {
        props: vec![Prop::Irot(3)],
        gain: Some(&place),
        gain_size: (24, 32),
        map_props: vec![Prop::Irot(0)],
        ..Spec::new(64, 48, &grey)
    });
    let g = gain_map(&bytes, &Options::default()).unwrap().unwrap().map;
    assert_eq!((g.width, g.height, corner(&g)), (24, 32, 0));
}

/// The other way round: an upright picture whose map lies down and says how to turn it.
#[test]
fn a_map_is_turned_as_its_own_item_says() {
    let d = read((48, 64), vec![], (32, 24), vec![Prop::Irot(1)]);
    assert_eq!((d.width, d.height, corner(&d)), (24, 32, place(31, 0)));
    // upside down in its own way: no shape tells, its item does
    let d = read((64, 48), vec![], (32, 24), vec![Prop::Irot(2)]);
    assert_eq!((d.width, d.height, corner(&d)), (32, 24, place(31, 23)));
    // a mirrored selfie's map, turned and then mirrored as its item lists them
    let d = read((64, 48), vec![Prop::Irot(3), Prop::Imir(1)], (32, 24), vec![Prop::Irot(3), Prop::Imir(1)]);
    assert_eq!((d.width, d.height, corner(&d)), (24, 32, 0));
}

/// Every iPhone photo before: the map is stored as the picture is, and turned alike.
#[test]
fn a_map_stored_like_the_picture_is_turned_like_it() {
    for own in [vec![Prop::Irot(3)], vec![]] {
        let d = read((64, 48), vec![Prop::Irot(3)], (32, 24), own.clone());
        assert_eq!((d.width, d.height, corner(&d)), (24, 32, place(0, 23)), "{own:?}");
    }
    // a map whose item leaves the picture's turn out, though it is stored lying down as the picture is
    let d = read((64, 48), vec![Prop::Irot(3)], (32, 24), vec![Prop::Irot(0)]);
    assert_eq!((d.width, d.height, corner(&d)), (24, 32, place(0, 23)));
    // as stored, when the transforms are not wanted
    let bytes = build(&Spec {
        props: vec![Prop::Irot(3)],
        depth: Some(&place),
        depth_size: (32, 24),
        map_props: vec![Prop::Irot(3)],
        ..Spec::new(64, 48, &grey)
    });
    let d = depth(&bytes, &Options { apply_transforms: false, ..Options::default() }).unwrap().unwrap();
    assert_eq!((d.width, d.height, corner(&d)), (32, 24, 0));
}

#[test]
fn a_file_without_depth_or_a_damaged_one_has_none() {
    assert_eq!(depth(&build(&Spec::new(64, 32, &grey)), &Options::default()).unwrap(), None);
    let bytes = build(&Spec {
        props: vec![Prop::Irot(3)],
        depth: Some(&place),
        depth_size: (24, 32),
        map_props: vec![Prop::Irot(0)],
        ..Spec::new(64, 48, &grey)
    });
    for cut in (0..bytes.len()).step_by(11) {
        let _ = depth(&bytes[..cut], &Options::default());
    }
    // a hostile item listing its turns over and over
    let many = build(&Spec { depth: Some(&place), depth_size: (32, 24), map_props: vec![Prop::Irot(1); 100], ..Spec::new(64, 48, &grey) });
    assert!(depth(&many, &Options::default()).is_err());
}
