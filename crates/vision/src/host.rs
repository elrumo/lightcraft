//! Models a native frontend runs itself: the engine prepares a model's inputs and reads its answer as it does for its
//! own runtimes, and the frontend runs the network on the system's own machine-learning runtime, where it can use the
//! GPU and a neural accelerator (on an M1 Max, Depth Anything 3 Small took 0.47 s and 10.8 J of CPU on rten, and
//! 0.10 s and 0.03 J of CPU there). The models are downloaded like the others (pinned files in the models folder), in
//! the frontend's format; this crate only carries the call.

use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, PoisonError, RwLock};
use std::time::Duration;

/// Where the frontend may run a model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Units {
    /// Anywhere: the neural accelerator first.
    All,
    /// The CPU and the GPU only (a model whose answers are wrong at the accelerator's precision).
    CpuAndGpu,
    /// The CPU and the neural accelerator only, never the GPU: a model whose weights the GPU expands to 16-bit in
    /// memory (Stable Diffusion's 6-bit UNet: 3.8 GB of footprint on the GPU against about 50 MB there).
    NeuralEngine,
}

impl Units {
    pub fn key(self) -> &'static str {
        match self {
            Units::All => "all",
            Units::CpuAndGpu => "cpuAndGPU",
            Units::NeuralEngine => "cpuAndNeuralEngine",
        }
    }
}

/// One input: its name in the model, its shape and its numbers (row-major, as many as the shape holds).
pub struct Input<'a> {
    pub name: &'a str,
    pub shape: Vec<usize>,
    pub data: &'a [f32],
}

/// One run: the model's id and its folder of downloaded files, the function of it to run (a model made of several, one
/// per input size an accelerator wants fixed; `None`: its only one), where it may run, its inputs, and its answer's name
/// and length (the frontend writes that many numbers, row-major).
pub struct Request<'a> {
    pub model: &'a str,
    pub dir: &'a Path,
    pub function: Option<&'a str>,
    pub units: Units,
    pub inputs: &'a [Input<'a>],
    pub output: &'a str,
    pub output_len: usize,
}

/// What runs a request: the answer's numbers, or why it couldn't.
pub type Runner = Arc<dyn Fn(&Request<'_>) -> Result<Vec<f32>, String> + Send + Sync>;

static RUNNER: RwLock<Option<Runner>> = RwLock::new(None);

/// Have `runner` run the models a frontend runs itself from now on (`None`: none; the engine's own runtimes run theirs).
pub fn set_runner(runner: Option<Runner>) {
    *RUNNER.write().unwrap_or_else(PoisonError::into_inner) = runner;
}

/// Whether a frontend runs models now.
pub fn available() -> bool {
    RUNNER.read().unwrap_or_else(PoisonError::into_inner).is_some()
}

/// Run `request` on the frontend: its answer, checked to be `output_len` finite numbers.
pub fn run(request: &Request<'_>) -> Result<Vec<f32>, String> {
    let runner = RUNNER.read().unwrap_or_else(PoisonError::into_inner).clone().ok_or("no frontend runs this model here")?;
    for i in request.inputs {
        if i.shape.iter().try_fold(1usize, |n, d| n.checked_mul(*d)) != Some(i.data.len()) {
            return Err(format!("input `{}` holds {} numbers, not its shape's", i.name, i.data.len()));
        }
    }
    let out = runner(request)?;
    if out.len() != request.output_len {
        return Err(format!("{} answered {} numbers, not {}", request.model, out.len(), request.output_len));
    }
    if out.iter().any(|v| !v.is_finite()) {
        return Err(format!("{} answered numbers that aren't finite", request.model));
    }
    Ok(out)
}

/// How often a [`run_watched`] caller asks whether to stop.
const LOOK: Duration = Duration::from_millis(50);

/// The models a [`run_watched`] call is in the frontend with now.
static BUSY: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Told when one leaves [`BUSY`].
static FREED: Condvar = Condvar::new();

/// A model's place in [`BUSY`], given back when dropped (also when the frontend's runner panics).
struct Slot(String);

impl Slot {
    /// Waits until no call of `model` is in the frontend; `None` when `cancelled` said to stop first.
    fn take(model: &str, cancelled: &dyn Fn() -> bool) -> Option<Slot> {
        let mut busy = BUSY.lock().unwrap_or_else(PoisonError::into_inner);
        while !cancelled() {
            if !busy.iter().any(|b| b == model) {
                busy.push(model.to_string());
                return Some(Slot(model.to_string()));
            }
            busy = FREED.wait_timeout(busy, LOOK).unwrap_or_else(PoisonError::into_inner).0;
        }
        None
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        BUSY.lock().unwrap_or_else(PoisonError::into_inner).retain(|b| *b != self.0);
        FREED.notify_all();
    }
}

/// [`run`] for work a person can stop: `Ok(None)` as soon as `cancelled` says so. A frontend's first load of a model
/// can be minutes in the system's compiler, which nothing interrupts, so the call is made on a thread of its own and
/// let go of: it ends when it ends and its answer is dropped. A later call of the same model waits for it (one at a
/// time), so it finds the model loaded instead of loading it a second time beside it.
pub fn run_watched(request: &Request<'_>, cancelled: &dyn Fn() -> bool) -> Result<Option<Vec<f32>>, String> {
    let Some(slot) = Slot::take(request.model, cancelled) else { return Ok(None) };
    let inputs: Vec<(String, Vec<usize>, Vec<f32>)> = request.inputs.iter().map(|i| (i.name.to_string(), i.shape.clone(), i.data.to_vec())).collect();
    let (dir, function, units) = (request.dir.to_path_buf(), request.function.map(str::to_string), request.units);
    let (output, output_len) = (request.output.to_string(), request.output_len);
    let qos = lightcraft_sysmem::Qos::current();
    let (tx, rx) = mpsc::channel();
    let call = move || {
        qos.apply();
        let inputs: Vec<Input<'_>> = inputs.iter().map(|(name, shape, data)| Input { name, shape: shape.clone(), data }).collect();
        let answer = run(&Request { model: &slot.0, dir: &dir, function: function.as_deref(), units, inputs: &inputs, output: &output, output_len });
        drop(slot);
        // (nobody listens when it was let go of)
        let _ = tx.send(answer);
    };
    std::thread::Builder::new().name("host-model".into()).spawn(call).map_err(|e| format!("can't start a thread for {}: {e}", request.model))?;
    loop {
        match rx.recv_timeout(LOOK) {
            Ok(answer) => return answer.map(Some),
            Err(RecvTimeoutError::Timeout) if cancelled() => return Ok(None),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err(format!("{} stopped without an answer", request.model)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    // (one test: the runner is process-wide)
    #[test]
    fn a_frontends_runner_is_asked_and_its_answer_checked() {
        let dir = Path::new("/models/x");
        let data = [1.0f32, 2.0, 3.0, 4.0];
        let req =
            |inputs: &[Input<'_>], len| run(&Request { model: "x", dir, function: None, units: Units::All, inputs, output: "out", output_len: len });
        let input = || [Input { name: "a", shape: vec![1, 4], data: &data }];
        set_runner(None);
        assert!(!available() && req(&input(), 4).is_err(), "nobody runs it");
        set_runner(Some(Arc::new(|r: &Request<'_>| {
            let a = r.inputs.first().ok_or("no input")?;
            Ok(a.data.iter().map(|v| v * 2.0).collect())
        })));
        assert!(available());
        assert_eq!(req(&input(), 4), Ok(vec![2.0, 4.0, 6.0, 8.0]));
        assert!(req(&input(), 5).is_err(), "a short answer");
        assert!(req(&[Input { name: "a", shape: vec![2, 4], data: &data }], 4).is_err(), "an input that isn't its shape");
        let watched = |cancelled: &dyn Fn() -> bool| {
            let inputs = input();
            run_watched(&Request { model: "x", dir, function: None, units: Units::All, inputs: &inputs, output: "out", output_len: 4 }, cancelled)
        };
        assert_eq!(watched(&|| false), Ok(Some(vec![2.0, 4.0, 6.0, 8.0])));
        assert_eq!(watched(&|| true), Ok(None), "stopped before it started");

        // a load that can't be interrupted: the stopped caller is let go at once, and the next one waits for that load
        // instead of starting a second one beside it
        let (open, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let (inside, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (i, m) = (inside.clone(), most.clone());
        set_runner(Some(Arc::new(move |r: &Request<'_>| {
            m.fetch_max(i.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            let _ = gate.lock().unwrap().recv();
            i.fetch_sub(1, Ordering::SeqCst);
            Ok(vec![7.0; r.output_len])
        })));
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            let first = s.spawn(|| watched(&|| stop.load(Ordering::SeqCst)));
            while inside.load(Ordering::SeqCst) == 0 {
                std::thread::yield_now();
            }
            stop.store(true, Ordering::SeqCst);
            assert_eq!(first.join().unwrap(), Ok(None), "let go of while the frontend still loads");
            assert_eq!(inside.load(Ordering::SeqCst), 1);
            let next = s.spawn(|| watched(&|| false));
            std::thread::sleep(LOOK * 2);
            assert_eq!(inside.load(Ordering::SeqCst), 1, "it waits for the first load");
            open.send(()).unwrap();
            open.send(()).unwrap();
            assert_eq!(next.join().unwrap(), Ok(Some(vec![7.0; 4])));
        });
        assert_eq!(most.load(Ordering::SeqCst), 1);
        // a runner that panics is an error, and its place is given back
        set_runner(Some(Arc::new(|_: &Request<'_>| panic!("a test's"))));
        assert!(watched(&|| false).is_err());
        set_runner(Some(Arc::new(|r: &Request<'_>| Ok(vec![1.0; r.output_len]))));
        assert_eq!(watched(&|| false), Ok(Some(vec![1.0; 4])));
        set_runner(None);
        assert!(!available());
    }
}
