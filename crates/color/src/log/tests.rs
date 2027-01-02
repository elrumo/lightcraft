use super::*;

/// Scene reflectance at nine code values of each curve, as an independent implementation of the makers' papers gives it
/// (colour-science 0.4.7, BSD-3-Clause; values only).
const CODES: [f64; 9] = [0.0, 0.05, 0.11, 0.14, 0.2, 0.35, 0.5, 0.7, 1.0];
#[rustfmt::skip]
const REFERENCE: &[(&str, [f64; 9])] = &[
    ("canon-log3", [-0.07381334, -0.0377865347, -0.00688945086, 0.00677811487, 0.0376367243, 0.190158704, 0.580777405, 2.18543492, 14.6683014]),
    ("canon-log2", [-0.0147269036, -0.00522022181, 0.00183512105, 0.00586714876, 0.0183820657, 0.109779002, 0.492082212, 3.37575215, 59.2345017]),
    ("canon-log", [-0.0787201813, -0.041180139, -0.00707625418, 0.00695724344, 0.0410187006, 0.189175781, 0.506697802, 1.5562631, 7.46631844]),
    ("s-log3", [-0.0140236959, -0.00647304281, 0.00258774094, 0.00711813282, 0.0185130865, 0.100116174, 0.415263392, 2.56671969, 38.4209343]),
    ("s-log2", [-0.0262106336, -0.0113606336, 0.00691627006, 0.0181284511, 0.0479173469, 0.195310317, 0.569688636, 2.09215026, 13.7582741]),
    ("v-log", [-0.0223214286, -0.0133928571, -0.00267857143, 0.00267857143, 0.0137196438, 0.085089143, 0.383348898, 2.63053387, 46.085528]),
    ("n-log", [-0.0075, -0.00701269951, -0.00231122443, 0.00319722026, 0.0236872311, 0.159644067, 0.488377471, 1.91043952, 14.7808634]),
    ("f-log", [-0.0106304857, -0.00490680067, 0.00206013119, 0.00629911942, 0.0178078232, 0.0778861322, 0.241533495, 0.96661327, 7.28132488]),
    ("f-log2", [-0.0105533737, -0.00487120745, 0.00203638036, 0.00649458186, 0.0202332379, 0.118757817, 0.52155654, 3.47413064, 58.250874]),
    ("d-log", [-0.0154190871, -0.00712033195, 0.00283817427, 0.00781742739, 0.0211763854, 0.112350524, 0.462534018, 2.83687164, 41.9993927]),
    ("apple-log", [-0.05641088, -0.0238936453, -0.0081800267, -0.00199913917, 0.00862358932, 0.0521790753, 0.198913887, 1.04558104, 12.0000021]),
    ("l-log", [-0.01125, -0.005, 0.0025, 0.00637168371, 0.0165387292, 0.0823823856, 0.319012218, 1.79594527, 23.3009314]),
    ("logc3", [-0.0172904183, -0.00797536354, 0.00320270211, 0.00879173494, 0.0225570117, 0.11986426, 0.513383396, 3.3589894, 55.0795767]),
    ("logc4", [-0.0180569961, -0.0105468451, 0.00576926234, 0.0188034105, 0.0615344372, 0.4202089, 2.20496308, 18.946404, 469.8]),
    ("log3g10", [-0.01, -0.00569909383, 0.00342217098, 0.0105759561, 0.0335551926, 0.216655035, 1.07071597, 8.45615335, 184.322348]),
    ("bmd-film5", [-0.0111625003, -0.0051264816, 0.00211674079, 0.00576494688, 0.0169581562, 0.120588971, 0.702539599, 7.06175205, 222.860944]),
];

#[test]
fn every_published_curve_matches_the_reference() {
    for (id, values) in REFERENCE {
        let p = LogProfile::from_id(id).unwrap();
        for (y, want) in CODES.iter().zip(values) {
            let got = p.decode(*y);
            assert!((got - want).abs() <= 1e-5 + want.abs() * 2e-5, "{id} at {y}: {got} for {want}");
        }
    }
}

/// An 18 % grey card at the code value each maker's paper gives for it.
#[test]
fn a_grey_card_decodes_to_18_percent() {
    for (p, code) in [
        (LogProfile::CanonLog3, 0.343_389_6),
        (LogProfile::CanonLog2, 0.398_254_7),
        (LogProfile::SLog3, 420.0 / 1023.0),
        (LogProfile::VLog, 433.0 / 1023.0),
        (LogProfile::AppleLog2, 0.488_272),
        (LogProfile::SamsungLog, 0.527_859),
        (LogProfile::LogC4, 0.278_396),
        (LogProfile::Log3G10, 1.0 / 3.0),
        (LogProfile::BmdFilm5, 0.383_562),
        (LogProfile::DLogM, 0.407),
    ] {
        let x = p.decode(code);
        assert!((x - 0.18).abs() < 0.0015, "{}: {x}", p.id());
    }
}

#[test]
fn every_curve_rises_and_has_no_step() {
    for p in LogProfile::ALL {
        let mut last = p.decode(0.0);
        for i in 1..=2000 {
            let x = p.decode(f64::from(i) / 2000.0);
            assert!(x.is_finite() && x >= last, "{} falls at {i}", p.id());
            // (a step between two segments would be many times the slope around it)
            assert!(x - last <= 0.004 + last.abs() * 0.03, "{} jumps at {i}: {last} to {x}", p.id());
            last = x;
        }
        assert!(p.decode(f64::NAN).is_finite() && p.decode(f64::INFINITY).is_finite() && p.decode(-9.0).is_finite());
    }
}

/// The primaries lead to the working space as the reference's matrices do, and grey stays grey in all of them.
#[test]
fn the_primaries_lead_to_the_working_space() {
    #[rustfmt::skip]
    let reference: &[(&str, [[f64; 3]; 3])] = &[
        ("canon-log3", [[1.138736, -0.026769, -0.111968], [-0.055208, 1.315573, -0.260366], [-0.007659, -0.257698, 1.265357]]),
        ("s-log3", [[1.118857, -0.059832, -0.059025], [-0.03312, 1.185737, -0.152617], [-0.008245, -0.027038, 1.035283]]),
        ("s-log3-cine", [[0.960046, 0.119533, -0.079579], [-0.052239, 1.264306, -0.212066], [-0.028841, -0.059521, 1.088361]]),
        ("v-log", [[1.076353, -0.013145, -0.063208], [-0.031862, 1.151053, -0.119191], [-0.007932, -0.034803, 1.042735]]),
        ("f-log2c", [[1.253541, -0.229486, -0.024055], [-0.065489, 1.185981, -0.120492], [0.001733, -0.03138, 1.029647]]),
        ("d-log", [[1.016655, 0.064972, -0.081627], [0.025058, 1.183829, -0.208887], [-0.017872, -0.10971, 1.127582]]),
        ("logc3", [[0.990688, 0.09254, -0.083228], [0.046632, 1.187527, -0.234159], [0.001404, -0.094602, 1.093198]]),
        ("logc4", [[1.119469, -0.055196, -0.064273], [-0.058484, 1.176735, -0.11825], [0.001547, -0.031135, 1.029588]]),
        ("log3g10", [[1.180431, -0.09404, -0.086391], [-0.028017, 1.311442, -0.283425], [-0.07436, -0.362078, 1.436437]]),
        ("bmd-film5", [[0.953339, 0.104136, -0.057475], [0.028371, 1.197763, -0.226135], [-0.028506, -0.113355, 1.141861]]),
    ];
    for (id, want) in reference {
        let got = LogProfile::from_id(id).unwrap().to_working().0;
        for (g, w) in got.iter().flatten().zip(want.iter().flatten()) {
            assert!((g - w).abs() < 2e-4, "{id}: {got:?}");
        }
    }
    for p in LogProfile::ALL {
        let grey = p.to_working().apply([0.18; 3]);
        assert!(grey.iter().all(|v| (v - 0.18).abs() < 1e-3), "{}: {grey:?}", p.id());
    }
}

#[test]
fn ids_are_unique_and_lead_back() {
    for p in LogProfile::ALL {
        assert_eq!(LogProfile::from_id(p.id()), Some(*p));
        assert_eq!(LogProfile::ALL.iter().filter(|q| q.id() == p.id() || q.name() == p.name()).count(), 1, "{}", p.id());
        assert!(!p.maker().is_empty());
    }
    assert_eq!(LogProfile::from_id("canon-log-9"), None);
}

#[test]
fn a_video_range_signal_is_read_where_its_samples_sit() {
    assert!((LogProfile::signal_to_code(0.0, false) - 64.0 / 1023.0).abs() < 1e-12);
    assert!((LogProfile::signal_to_code(1.0, false) - 940.0 / 1023.0).abs() < 1e-12);
    assert_eq!(LogProfile::signal_to_code(0.4, true), 0.4);
}

#[test]
fn a_colour_out_of_gamut_keeps_its_light_and_hue() {
    let c = [0.02f32, -0.05, 0.9];
    let h = hold_gamut(c);
    assert!(h.iter().all(|v| *v >= 0.0), "{h:?}");
    // (this one's luminance is above 0, so it is kept)
    assert!((crate::luminance_2020(h) - crate::luminance_2020(c)).abs() < 1e-5, "{h:?}");
    assert!(h[2] > h[0] && h[0] > h[1] - 1e-6, "{h:?}");
    assert_eq!(hold_gamut([0.1, 0.2, 0.3]), [0.1, 0.2, 0.3]);
    assert_eq!(hold_gamut([-0.1, -0.2, 0.0]), [0.0; 3]);
}

/// The encoded code value of `light` (scene reflectance) in `profile`, found by halving: the curves rise.
fn encode(profile: LogProfile, light: f64) -> f64 {
    let (mut lo, mut hi) = (0.0, 1.0);
    for _ in 0..40 {
        let mid = (lo + hi) / 2.0;
        if profile.decode(mid) < light { lo = mid } else { hi = mid }
    }
    (lo + hi) / 2.0
}

/// A scene of soft colours from deep shade to a bright sky, recorded in every profile, looks like log; the same scene in an ordinary picture, a
/// colourful one and a plain card don't.
#[test]
fn log_footage_is_told_from_an_ordinary_picture() {
    let scene: Vec<[f64; 3]> = (0..4096)
        .map(|i| {
            let light = 0.01 * 2f64.powf(8.0 * ((i % 64) as f64 / 63.0));
            let tint = [0.08, 0.0, -0.08][(i / 64) % 3];
            [light * (1.0 + tint), light, light * (1.0 - tint)]
        })
        .collect();
    for p in LogProfile::ALL {
        let shown: Vec<[f32; 3]> = scene.iter().map(|c| c.map(|v| encode(*p, v) as f32)).collect();
        assert!(looks_like_log(&shown), "{}", p.id());
    }
    let ordinary: Vec<[f32; 3]> = scene.iter().map(|c| c.map(|v| crate::transfer::linear_to_srgb((v as f32).clamp(0.0, 1.0)))).collect();
    assert!(!looks_like_log(&ordinary));
    let colourful: Vec<[f32; 3]> = (0..4096).map(|i| if i % 2 == 0 { [0.7, 0.3, 0.2] } else { [0.2, 0.4, 0.6] }).collect();
    assert!(!looks_like_log(&colourful));
    assert!(!looks_like_log(&[[0.4; 3]; 4096]), "a plain card");
    assert!(!looks_like_log(&[]) && !looks_like_log(&[[f32::NAN; 3]; 4096]));
}

#[test]
fn a_makers_usual_profile_is_its_own() {
    for (make, want) in [
        ("Canon", LogProfile::CanonLog3),
        ("SONY", LogProfile::SLog3Cine),
        ("NIKON CORPORATION", LogProfile::NLog),
        ("Apple", LogProfile::AppleLog),
        ("LEICA CAMERA AG", LogProfile::LLog),
        ("RED Digital Cinema", LogProfile::Log3G10),
    ] {
        assert_eq!(LogProfile::usual(make), Some(want), "{make}");
    }
    assert!(["", "GoPro", "Reduct", "Insta360"].iter().all(|m| LogProfile::usual(m).is_none()));
    for p in LogProfile::ALL {
        assert_eq!(LogProfile::usual(p.maker()).map(LogProfile::maker), Some(p.maker()), "{}", p.id());
    }
}
