//! Glow's no-glow brush (`lightcraft_pipeline::glow::apply_in`): strokes painted where the photo keeps no glow. The
//! sliders are develop controls (`glow.*` through `develop.set`); these paint and clear what a slider can't.

use lightcraft_develop::Glow;
use serde_json::{Value, json};

use super::lensblur::{MAX_STROKES, stroke_param};
use super::{CommandSpec, bad, bool_or, cmd, has_active};
use crate::{Result, Session};

/// Change the active photo's Glow with `f` as one undo step labelled `label`; how many strokes it then has.
fn edit(s: &mut Session, c: &str, label: &str, f: impl FnOnce(&mut Glow) -> Result<()>) -> Result<Value> {
    let id = s.active().ok_or_else(|| bad(c, "no active photo"))?;
    let mut d = (*s.develop_of(id).unwrap_or_default()).clone();
    f(&mut d.glow)?;
    let strokes = d.glow.exclude.len();
    s.set_develop(id, d, label)?;
    Ok(json!({ "strokes": strokes }))
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            "glow.brushStroke",
            "Glow Brush",
            [],
            None,
            "{points: [[x,y],…] normalized, erase?: bool, size?: fraction of the long edge (0.03), feather?, flow?, density?, autoMask?: bool} — paints where the photo keeps no glow; an erase stroke takes painting back → {strokes}",
            has_active,
            |s, p| {
                const C: &str = "glow.brushStroke";
                let erase = bool_or(p, "erase", false);
                let stroke = stroke_param(p, C, erase)?;
                edit(s, C, if erase { "Glow Brush Erase" } else { "Glow Brush" }, |g| {
                    if g.exclude.len() >= MAX_STROKES {
                        return Err(bad(C, format!("at most {MAX_STROKES} strokes: clear the brush first")));
                    }
                    // (erasing before anything is painted takes nothing back)
                    if !erase || !g.exclude.is_empty() {
                        g.exclude.push(stroke);
                    }
                    Ok(())
                })
            }
        ),
        cmd!("glow.clearBrush", "Clear Glow Brush", [], None, "{} — removes the no-glow strokes → {strokes}", has_active, |s, _p| {
            edit(s, "glow.clearBrush", "Clear Glow Brush", |g| {
                g.exclude.clear();
                Ok(())
            })
        }),
    ]
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::Session;

    #[test]
    fn the_glow_brush_paints_erases_clears_and_undoes() {
        let mut s = Session::with_demo();
        let id = s.visible()[0];
        s.execute("library.select", &json!({"ids": [id.0], "active": id.0})).unwrap();
        let stroke = json!({"points": [[0.5, 0.5], [0.6, 0.5]], "size": 0.05});
        // (an erase before anything is painted leaves nothing)
        let r = s.execute("glow.brushStroke", &json!({"points": [[0.5, 0.5]], "erase": true})).unwrap();
        assert_eq!(r["strokes"], 0);
        assert_eq!(s.execute("glow.brushStroke", &stroke).unwrap()["strokes"], 1);
        let mut erase = stroke.clone();
        erase["erase"] = json!(true);
        assert_eq!(s.execute("glow.brushStroke", &erase).unwrap()["strokes"], 2);
        let g = &s.develop_of(id).unwrap().glow;
        assert!(!g.exclude[0].erase && g.exclude[1].erase);
        assert!((g.exclude[0].size - 0.05).abs() < 1e-12);
        assert!(s.execute("glow.brushStroke", &json!({"points": []})).is_err(), "a stroke without points is refused");
        assert!(s.execute("glow.brushStroke", &json!({"points": [[f64::NAN, 0.5]]})).is_err());
        assert_eq!(s.execute("glow.clearBrush", &json!({})).unwrap()["strokes"], 0);
        s.execute("edit.undo", &json!({})).unwrap();
        assert_eq!(s.develop_of(id).unwrap().glow.exclude.len(), 2, "one undo brings the cleared strokes back");
    }
}
