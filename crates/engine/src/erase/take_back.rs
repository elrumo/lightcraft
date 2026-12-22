//! A cancelled AI Remove stroke taken back: the photo and its undo history go back to what they were before it.

use std::sync::Arc;

use lightcraft_catalog::{HistoryStep, Op, PhotoId};
use lightcraft_develop::DevelopSettings;

use super::SpotKey;
use crate::{Result, Session};

/// The stroke being taken out of its photo's steps.
struct Gone<'a> {
    photo: PhotoId,
    key: &'a SpotKey,
    /// The settings its own History step holds, when that step goes too.
    step: Option<Arc<DevelopSettings>>,
    /// Settings already cleaned and what they became: the steps share their settings, and go on sharing them.
    cleaned: Vec<(Arc<DevelopSettings>, Arc<DevelopSettings>)>,
}

/// The ops in `op`, out of their batches, in the order they are applied.
fn flat(op: &Op) -> Vec<&Op> {
    let (mut out, mut pending) = (Vec::new(), vec![op]);
    while let Some(op) = pending.pop() {
        match op {
            Op::Batch { ops } => pending.extend(ops.iter().rev()),
            op => out.push(op),
        }
    }
    out
}

fn sets_a_cursor(op: &Op) -> bool {
    flat(op).iter().any(|o| matches!(o, Op::SetHistoryCursor { cursor: Some(_), .. }))
}

impl Gone<'_> {
    /// Whether `d` has the stroke (as it is while its fill is painted: a spot like it that was filled is another one).
    fn is_in(&self, d: &DevelopSettings) -> bool {
        d.spots.iter().any(|s| s.fill.is_none() && self.key.is(s))
    }

    /// The settings `op` leaves the photo with, when it sets them.
    fn left_by<'o>(&self, op: &'o Op) -> Option<&'o Arc<DevelopSettings>> {
        flat(op).into_iter().rev().find_map(|o| match o {
            Op::SetDevelop { id, settings, .. } if *id == self.photo => Some(settings),
            _ => None,
        })
    }

    /// Whether `op` changes nothing but this photo's settings and their History.
    fn only_edits(&self, op: &Op) -> bool {
        flat(op).iter().all(|o| match o {
            Op::SetDevelop { id, .. } | Op::SetHistory { id, .. } | Op::SetHistoryCursor { id, .. } => *id == self.photo,
            _ => false,
        })
    }

    /// `d` without the stroke.
    fn settings(&mut self, d: &Arc<DevelopSettings>) -> Arc<DevelopSettings> {
        if !self.is_in(d) {
            return d.clone();
        }
        if let Some((_, clean)) = self.cleaned.iter().find(|(old, _)| Arc::ptr_eq(old, d)) {
            return clean.clone();
        }
        let mut clean = (**d).clone();
        clean.spots.retain(|s| s.fill.is_some() || !self.key.is(s));
        let clean = Arc::new(clean);
        self.cleaned.push((d.clone(), clean.clone()));
        clean
    }

    fn history(&mut self, steps: &mut Vec<HistoryStep>) {
        if let Some(own) = &self.step {
            steps.retain(|s| !Arc::ptr_eq(&s.settings, own));
        }
        for s in steps {
            s.settings = self.settings(&s.settings);
        }
    }

    /// `op` (what an undo or a redo applies) made to bring back what it does without the stroke.
    fn op(&mut self, op: &mut Op) {
        let mut pending = vec![op];
        while let Some(op) = pending.pop() {
            match op {
                Op::Batch { ops } => pending.extend(ops),
                Op::SetDevelop { id, settings, .. } if *id == self.photo => *settings = self.settings(settings),
                Op::SetHistory { id, history } if *id == self.photo => self.history(history),
                _ => {}
            }
        }
    }
}

impl Session {
    /// Take back the stroke `key` names on `photo`: its fill was cancelled. The photo goes back to how it was before the
    /// stroke and the stroke's undo step goes, not to be redone; edits made since stay, their steps without the stroke.
    /// Nothing happens when the stroke isn't there any more (undone, deleted or moved meanwhile).
    pub(super) fn take_back_stroke(&mut self, photo: PhotoId, key: &SpotKey) -> Result<()> {
        let Some(shown) = self.develop_of(photo) else { return Ok(()) };
        let here = self.active() == Some(photo);
        let selected = self.active_spot.filter(|_| here).and_then(|i| shown.spots.get(i)).cloned();
        // an edit still held on the photo (a slider, a pinch) is no step yet: put aside, and put back without the stroke
        let mut held = self.interaction.take_if(|i| i.photo == photo);
        let aside = |settings, label: &str| Op::SetDevelop { id: photo, settings, label: label.into(), edited: None };
        let began = held.as_ref().map(|i| aside(i.original.clone(), &i.label));
        let mut taken = began.map_or(Ok(()), |op| self.apply_silent(op)).and_then(|()| self.take_back_step(photo, key));
        if let Some(i) = &mut held {
            i.original = self.develop_of(photo).unwrap_or_else(|| i.original.clone());
            let shown = Gone { photo, key, step: None, cleaned: Vec::new() }.settings(&shown);
            taken = self.apply_silent(aside(shown, &i.label)).and(taken);
        }
        self.interaction = held.or(self.interaction.take());
        if here {
            let d = self.develop_of(photo).unwrap_or_default();
            self.active_spot = selected.and_then(|s| d.spots.iter().position(|x| *x == s));
        }
        taken
    }

    /// [`Session::take_back_stroke`] for what is stored.
    fn take_back_step(&mut self, photo: PhotoId, key: &SpotKey) -> Result<()> {
        let mut gone = Gone { photo, key, step: None, cleaned: Vec::new() };
        let Some(p) = self.catalog.photo(photo).filter(|p| gone.is_in(&p.develop)) else { return Ok(()) };
        let (now, mut history, on_a_step) = (p.develop.clone(), p.history.clone(), p.history_cursor.is_some());
        // the stroke's own step: the newest whose undo leaves the photo without it
        let at = self.undo.iter().rposition(|e| gone.left_by(&e.op).is_some_and(|d| !gone.is_in(d))).unwrap_or(self.undo.len());
        let since = self.undo.iter().skip(at + 1).find_map(|e| gone.left_by(&e.op)).cloned();
        let made = since.clone().unwrap_or_else(|| now.clone());
        let clean = gone.settings(&made);
        let step = self.undo.get(at);
        let own = step.and_then(|e| gone.left_by(&e.op)).is_some_and(|before| *before == clean);
        let alone = step.is_some_and(|e| gone.only_edits(&e.op));
        // (a photo standing on an earlier History step counts its steps: they stay, the stroke's holding nothing new)
        let counted = on_a_step || self.undo.iter().skip(at).chain(&self.redo).any(|e| sets_a_cursor(&e.op));
        gone.step = (own && !counted).then_some(made);
        // not edited since: undone, exactly
        let undo = step.filter(|_| since.is_none() && (alone || at + 1 == self.undo.len())).map(|e| e.op.clone());
        let goes = undo.is_some() || (own && alone);
        let back = undo.unwrap_or_else(|| {
            gone.history(&mut history);
            let set = Op::SetDevelop { id: photo, settings: gone.settings(&now), label: "Remove".into(), edited: Some((self.clock)()) };
            Op::Batch { ops: vec![set, Op::SetHistory { id: photo, history }] }
        });
        self.apply_quiet(back)?;
        if goes {
            let stroke = self.undo.remove(at).op;
            // (edited since: undoing the first of those edits goes back to before the stroke, so to when the photo was edited
            // then and to its History then, which only the stroke's own step had)
            if let Some(next) = self.undo.iter_mut().skip(at).find(|e| gone.left_by(&e.op).is_some()) {
                next.op = Op::Batch { ops: flat(&next.op).into_iter().chain(flat(&stroke)).cloned().collect() };
            }
        }
        for e in self.undo.iter_mut().skip(at).chain(&mut self.redo) {
            gone.op(&mut e.op);
        }
        Ok(())
    }
}
