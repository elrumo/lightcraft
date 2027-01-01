//! Find Similar Photos in the app: on a worker thread under a row in the activity stack, as one of the app's tasks
//! (what it does and why it can't be done on the UI thread: [`lightcraft_apphost::similar`]).
//!
//! From a menu the command answers at once and says how it ended in a toast. A request from the
//! control channel (an agent, `mcp --connect`) gets the same `{photos}` as ever, when the search
//! ends; one that gave up waiting can ask again and is answered from what was read.

use std::sync::mpsc::Sender;

use lightcraft_apphost::similar;
use lightcraft_apphost::similar::End;
pub use lightcraft_apphost::similar::LABEL;
use serde_json::{Value, json};

use crate::LightcraftApp;
use crate::control::{self, Outcome};

/// Start a search for `p`: `end` runs on the UI thread when it is over. How many contents it has to
/// read at most, or why it can't start.
fn start(app: &mut LightcraftApp, p: &Value, end: impl FnOnce(&mut LightcraftApp, &egui::Context, End) + Send + 'static) -> Result<usize, String> {
    let (work, finish) = similar::prepare(&mut app.session, p)?;
    let (count, cancel) = (work.count(), work.cancel());
    let done = move |app: &mut LightcraftApp, ctx: &egui::Context, measured: similar::Measured| {
        let ended = finish.apply(&mut app.session, measured);
        end(app, ctx, ended);
    };
    crate::tasks::spawn_tracked(app, LABEL, similar::KIND, cancel, move |row| work.run(&row), done)?;
    Ok(count)
}

/// `library.findSimilar` from a menu: start reading → `{background: true, count}`. The grid shows
/// what it found, and a toast says how many.
pub fn command(app: &mut LightcraftApp, p: &Value) -> Result<Value, String> {
    let count = start(app, p, |app, ctx, end| match end {
        End::Found(answer) => {
            let n = answer["photos"].as_array().map_or(0, Vec::len);
            app.ui.view = app.ui.grid();
            app.toast(ctx, crate::i18n::tr_format!("{n} similar photo{} · View → Clear Filters to see all", if n == 1 { "" } else { "s" }, n = n));
        }
        // (whoever stopped it knows; a search of another library has nothing to say about this one)
        End::Dropped(_) => {}
        End::Failed(e) => app.toast(ctx, e),
    })?;
    Ok(json!({"background": true, "count": count}))
}

/// `library.findSimilar` from the control channel: `reply` gets the command's answer when the search
/// ends, and the view stays where the agent left it.
pub fn ask(app: &mut LightcraftApp, p: &Value, reply: Sender<Value>) -> Outcome {
    let started = start(app, p, move |_, _, end| {
        let answer = match end {
            End::Found(answer) => control::success(answer),
            End::Dropped(why) => control::failure(format!("library.findSimilar: {why}")),
            End::Failed(e) => control::failure(e),
        };
        // (a caller that gave up has no one to send to; what was read stays known for its next request)
        let _ = reply.send(answer);
    });
    match started {
        Ok(_) => Outcome::Later,
        Err(e) => Outcome::Done(control::failure(e)),
    }
}

/// Another library was opened: stop a search of the one before.
pub fn library_changed(app: &LightcraftApp) {
    similar::library_changed(&app.session);
}
