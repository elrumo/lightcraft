//! Opening a clip and decoding single pictures from it.

use filmcraft_isobmff::{ByteSource, CodecConfig, Mp4File, Track};
use lightcraft_raster::Rgb32f;

use lightcraft_color::log::LogProfile;

use crate::info::{VideoInfo, color_of, info_of, video_track};
use crate::yuv::{self, Color, Frame, Reading, Shoulder};
use crate::{Error, Result, guarded, host, timed};

/// The largest compressed picture read from a file.
const MAX_SAMPLE: u32 = 256 << 20;
/// The most pictures decoded to reach one: key frames further apart than this are not worth a seek.
const MAX_FEED: usize = 2000;
/// A poster frame darker than this (mean luma, black 0 to white 1) is a fade-in or a black leader; try another.
const DARK: f32 = 0.04;
/// A frontend's decoder is asked for a picture this long after it appears (seconds), so rounding the time to another clock's ticks
/// never names the picture before it.
const INTO: f64 = 0.001;

/// An open clip: its header, and the source its pictures are read from on demand.
pub struct Clip<S> {
    src: S,
    mp4: Mp4File,
    track: usize,
    info: VideoInfo,
    color: Color,
    /// The log profile its pictures are read with ([`Clip::with_log`]).
    log: Option<LogProfile>,
    /// The file it was opened from ([`Clip::open_path`]): what a frontend's decoder is given.
    path: Option<std::path::PathBuf>,
}

impl<S: ByteSource> Clip<S> {
    /// Read the header from `src`; pictures are fetched only when asked for.
    pub fn open(src: S) -> Result<Clip<S>> {
        let mp4 = guarded("reading the header", || Ok(filmcraft_isobmff::open(&src)?))?;
        let info = info_of(&src, &mp4)?;
        let (track, t) = video_track(&mp4).ok_or_else(|| Error::Malformed("no video track".into()))?;
        let color = color_of(t);
        Ok(Clip { src, mp4, track, info, color, log: None, path: None })
    }

    pub fn info(&self) -> &VideoInfo {
        &self.info
    }

    /// This clip with its pictures read as recorded with the log profile `log`: they come back as the light of the scene (linear
    /// Rec.2020, 0.18 a grey card, highlights above 1), as a raw's do, to be toned for a screen by the develop stages. `None`: as the file says.
    #[must_use]
    pub fn with_log(self, log: Option<LogProfile>) -> Self {
        Clip { log, ..self }
    }

    fn reading(&self, shoulder: Shoulder) -> Reading {
        self.log.map_or(Reading::Shown(shoulder), Reading::Scene)
    }

    /// A frontend's decoder's picture, read with the clip's log profile when it has one.
    fn host_picture(&self, path: &std::path::Path, seconds: f64, edge: usize) -> std::result::Result<Rgb32f, String> {
        let picture = host::picture(host::HostAsk { path, seconds, edge, signal: self.log.is_some() })?;
        Ok(match self.log {
            Some(profile) => yuv::scene_from_signal(picture, profile, self.color.full_range),
            None => picture,
        })
    }

    pub(crate) fn mp4(&self) -> &Mp4File {
        &self.mp4
    }

    pub(crate) fn source(&self) -> &S {
        &self.src
    }

    fn t(&self) -> Result<&Track> {
        self.mp4.tracks.get(self.track).ok_or_else(|| Error::Malformed("no video track".into()))
    }

    /// A good picture to stand for the clip: a key frame about a tenth of the way in (skipping black ones), decoded on
    /// its own, so a poster costs one picture however long the clip is. At most about twice `max_edge` on the long side.
    pub fn poster(&self, max_edge: usize) -> Result<Rgb32f> {
        self.poster_timed(max_edge).map(|(img, _)| img)
    }

    /// [`Self::poster`] and where in the clip it is, in seconds of presentation time (what [`Self::frame_at`] takes): a frontend
    /// that decodes clips itself takes the same picture.
    pub fn poster_timed(&self, max_edge: usize) -> Result<(Rgb32f, f64)> {
        let why = match self.supported().and_then(|()| self.own_poster(max_edge)) {
            Err(why) => why,
            done => return done,
        };
        let Some(path) = self.host_path(&why) else { return Err(why) };
        guarded("asking for a poster", || {
            let mut best: Option<(f32, (Rgb32f, f64))> = None;
            for key in self.poster_keys()? {
                let at = self.shown_from(key)?;
                let Ok(img) = self.host_picture(path, at + INTO, self.host_edge(max_edge)) else { continue };
                let luma = host::mean_luma(&img);
                if best.as_ref().is_none_or(|(l, _)| luma > *l) {
                    best = Some((luma, (img, at)));
                }
                if luma >= DARK {
                    break;
                }
            }
            best.map(|(_, poster)| poster).ok_or_else(|| why.clone())
        })
    }

    /// The key frames a poster is picked from, best first.
    fn poster_keys(&self) -> Result<Vec<usize>> {
        let t = self.t()?;
        let mut keys: Vec<usize> = Vec::new();
        for fraction in [0.1, 0.25, 0.5, 0.0] {
            let at = (t.duration as f64 * fraction) as i64;
            let Some(i) = t.sample_at_pts(at) else { continue };
            let key = t.sync_sample_before(i);
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        Ok(keys)
    }

    fn own_poster(&self, max_edge: usize) -> Result<(Rgb32f, f64)> {
        guarded("making a poster", || {
            let t = self.t()?;
            let mut best: Option<(f32, Frame)> = None;
            for key in self.poster_keys()? {
                let frame = timed("poster: decode", || self.decode(key, key, None))?;
                let frame = Frame { color: frame.color.or(self.color), ..frame };
                let luma = timed("poster: mean luma", || frame.mean_luma());
                let bright = luma >= DARK;
                if best.as_ref().is_none_or(|(l, _)| luma > *l) {
                    best = Some((luma, frame));
                }
                if bright {
                    break;
                }
            }
            let (_, frame) = best.ok_or_else(|| Error::Malformed("the clip has no pictures".into()))?;
            let seconds = if t.timescale > 0 { (frame.pts as f64 / f64::from(t.timescale)).max(0.0) } else { 0.0 };
            Ok((
                timed("poster: to_working", || yuv::to_working_within(&frame, max_edge, self.info.rotation, self.reading(Shoulder::Short)))?,
                seconds,
            ))
        })
    }

    /// The picture shown `seconds` into the clip (clamped to its length): the key frame before it is decoded, then every
    /// picture up to it. At most about twice `max_edge` on the long side.
    pub fn frame_at(&self, seconds: f64, max_edge: usize) -> Result<Rgb32f> {
        let why = match self.supported().and_then(|()| self.own_picture(seconds, max_edge)) {
            Err(why) => why,
            done => return done,
        };
        let Some(path) = self.host_path(&why) else { return Err(why) };
        guarded("asking for a picture", || {
            let at = self.shown_from(self.sample_at(seconds)?)?;
            self.host_picture(path, at + INTO, self.host_edge(max_edge)).map_err(|_| why.clone())
        })
    }

    /// The sample shown `seconds` into the clip (clamped to its length).
    fn sample_at(&self, seconds: f64) -> Result<usize> {
        let t = self.t()?;
        let secs = if seconds.is_finite() { seconds.clamp(0.0, self.info.duration.max(0.0)) } else { 0.0 };
        let ticks = (secs * f64::from(t.timescale)).round() as i64;
        t.sample_at_presentation_time(ticks).ok_or_else(|| Error::Malformed("the clip has no pictures".into()))
    }

    /// When sample `i` appears, in seconds of presentation time.
    fn shown_from(&self, i: usize) -> Result<f64> {
        let t = self.t()?;
        let s = t.samples.get(i).ok_or_else(|| Error::Malformed("a sample is missing".into()))?;
        Ok(if t.timescale > 0 { (s.pts.saturating_add(t.edit_offset) as f64 / f64::from(t.timescale)).max(0.0) } else { 0.0 })
    }

    fn own_picture(&self, seconds: f64, max_edge: usize) -> Result<Rgb32f> {
        guarded("decoding a picture", || {
            let t = self.t()?;
            let i = self.sample_at(seconds)?;
            let want = t.samples.get(i).map(|s| s.pts).ok_or_else(|| Error::Malformed("the clip has no pictures".into()))?;
            let frame = self.decode(t.sync_sample_before(i), i, Some(want))?;
            yuv::to_working(&Frame { color: frame.color.or(self.color), ..frame }, max_edge, self.info.rotation, self.reading(Shoulder::Short))
        })
    }

    /// Every picture shown from `start` to `end` seconds, in the order they are shown: `f(seconds, picture)` gets each (linear
    /// Rec.2020, at most about twice `max_edge` on the long side) and answers whether to go on. The key frame before `start` is
    /// decoded once and the clip is read forward from it, so a long stretch costs one pass, not a seek a picture.
    pub fn for_each_frame(&self, start: f64, end: f64, max_edge: usize, mut f: impl FnMut(f64, Rgb32f) -> Result<bool>) -> Result<()> {
        // (once `f` has had a picture, an error is the call's: it may be `f`'s own, and no picture is given twice)
        let mut given = false;
        let own = self.supported().and_then(|()| {
            self.own_frames(start, end, max_edge, |t, picture| {
                given = true;
                f(t, picture)
            })
        });
        let why = match own {
            Err(why) if !given => why,
            done => return done,
        };
        let Some(path) = self.host_path(&why) else { return Err(why) };
        guarded("asking for pictures", || {
            let mut times = (0..self.t()?.samples.len()).map(|i| self.shown_from(i)).collect::<Result<Vec<f64>>>()?;
            times.sort_by(f64::total_cmp);
            times.dedup();
            // ponytail: a seek a picture; a frontend that exports such clips itself reads them in one pass
            for t in times.into_iter().filter(|t| *t >= start - 0.001 && *t < end) {
                let picture = self.host_picture(path, t + INTO, self.host_edge(max_edge)).map_err(|_| why.clone())?;
                if !f(t, picture)? {
                    break;
                }
            }
            Ok(())
        })
    }

    fn own_frames(&self, start: f64, end: f64, max_edge: usize, mut f: impl FnMut(f64, Rgb32f) -> Result<bool>) -> Result<()> {
        guarded("decoding pictures", || {
            let t = self.t()?;
            let scale = f64::from(t.timescale);
            let first_ticks = (start.max(0.0) * scale).round() as i64;
            let first = t.sample_at_presentation_time(first_ticks).ok_or_else(|| Error::Malformed("the clip has no pictures".into()))?;
            let entry = t.codec().ok_or_else(|| Error::Malformed("the video track has no codec record".into()))?;
            let mut dec = Decoder::new(entry)?;
            // (a picture's time is half a frame of slack from the start asked for: 1/1000 s)
            let from = start - 0.001;
            let mut emit = |frames: Vec<Frame>| -> Result<bool> {
                for frame in frames {
                    let seconds = (frame.pts.saturating_add(t.edit_offset)) as f64 / scale;
                    if seconds < from {
                        continue;
                    }
                    if seconds >= end {
                        return Ok(false);
                    }
                    let frame = Frame { color: frame.color.or(self.color), ..frame };
                    if !f(seconds, yuv::to_working(&frame, max_edge, self.info.rotation, self.reading(Shoulder::Long))?)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            };
            for i in t.sync_sample_before(first)..t.samples.len() {
                let s = t.samples.get(i).ok_or_else(|| Error::Malformed("a sample is missing".into()))?;
                if s.size > MAX_SAMPLE {
                    return Err(Error::Malformed("a picture claims to be larger than 256 MiB".into()));
                }
                let data = self.mp4.read_sample(&self.src, self.track, i)?;
                if !emit(dec.feed(&data, s.pts)?)? {
                    return Ok(());
                }
            }
            emit(dec.flush())?;
            Ok(())
        })
    }

    fn supported(&self) -> Result<()> {
        match &self.info.unsupported {
            Some(why) => Err(Error::Unsupported(why.clone())),
            None => Ok(()),
        }
    }

    /// The file to give a frontend's decoder when this crate's own can't give a picture because of `why` (a file that can't be read is
    /// no question of decoders); `None` without a decoder or a file.
    fn host_path(&self, why: &Error) -> Option<&std::path::Path> {
        self.path.as_deref().filter(|_| host::installed() && !matches!(why, Error::Io(_)))
    }

    /// The long edge asked of a frontend's decoder: `max_edge`, never past the clip's own.
    fn host_edge(&self, max_edge: usize) -> usize {
        max_edge.min(self.info.width.max(self.info.height) as usize)
    }

    /// Decode samples `first..=last` in decode order and return the picture
    /// whose pts is `want` (the closest, when no picture has exactly it), or the first picture out when `want` is `None`.
    fn decode(&self, first: usize, last: usize, want: Option<i64>) -> Result<Frame> {
        let t = self.t()?;
        if last.saturating_sub(first) > MAX_FEED {
            return Err(Error::Unsupported("the key frames of this clip are too far apart to seek".into()));
        }
        let entry = t.codec().ok_or_else(|| Error::Malformed("the video track has no codec record".into()))?;
        let mut dec = Decoder::new(entry)?;
        let mut best: Option<(u64, Frame)> = None;
        let take = |frames: Vec<Frame>, best: &mut Option<(u64, Frame)>| -> bool {
            for f in frames {
                let diff = want.map_or(0, |w| f.pts.abs_diff(w));
                if best.as_ref().is_none_or(|(d, _)| diff < *d) {
                    *best = Some((diff, f));
                }
            }
            best.as_ref().is_some_and(|(d, _)| *d == 0)
        };
        for i in first..=last {
            let Some(s) = t.samples.get(i) else { break };
            if s.size > MAX_SAMPLE {
                return Err(Error::Malformed("a picture claims to be larger than 256 MiB".into()));
            }
            let data = timed("decode: read", || self.mp4.read_sample(&self.src, self.track, i))?;
            if take(timed("decode: feed", || dec.feed(&data, s.pts))?, &mut best) {
                break;
            }
        }
        // (the picture wanted is among those fed; the decoder may hold it for the ones that follow in show order, which
        // `flush` releases at once, where feeding on would decode pictures nobody asked for)
        if best.as_ref().is_none_or(|(d, _)| want.is_some() && *d != 0) {
            take(timed("decode: flush", || dec.flush()), &mut best);
        }
        best.map(|(_, f)| f).ok_or_else(|| Error::Malformed("the decoder produced no picture".into()))
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Clip<std::fs::File> {
    /// Open a clip on disk (reads only the box headers and `moov`).
    pub fn open_path(path: &std::path::Path) -> Result<Clip<std::fs::File>> {
        let f = std::fs::File::open(path).map_err(|e| Error::Io(format!("{}: {e}", path.display())))?;
        Ok(Clip { path: Some(path.to_path_buf()), ..Clip::open(f)? })
    }
}

/// The decoder of a track's codec.
enum Decoder {
    #[cfg(feature = "h264")]
    H264(Box<filmcraft_h264::Decoder>),
    #[cfg(feature = "hevc")]
    Hevc(Box<craft_video::hevc::decode::Decoder>),
}

impl Decoder {
    fn new(codec: &CodecConfig) -> Result<Decoder> {
        match codec {
            #[cfg(feature = "h264")]
            CodecConfig::Avc(c) => {
                let mut d = filmcraft_h264::Decoder::with_threads(1);
                d.configure_avcc(&c.to_bytes()).map_err(|e| Error::Malformed(e.to_string()))?;
                Ok(Decoder::H264(Box::new(d)))
            }
            #[cfg(feature = "hevc")]
            CodecConfig::Hevc(c) => {
                let mut d = craft_video::hevc::decode::Decoder::with_threads(1);
                d.configure_hvcc(&c.to_bytes()).map_err(|e| Error::Malformed(e.to_string()))?;
                Ok(Decoder::Hevc(Box::new(d)))
            }
            _ => Err(Error::Unsupported("this video codec is not supported".into())),
        }
    }

    fn feed(&mut self, data: &[u8], pts: i64) -> Result<Vec<Frame>> {
        match self {
            #[cfg(feature = "h264")]
            Decoder::H264(d) => Ok(d.decode(data, pts).map_err(|e| Error::Malformed(e.to_string()))?.into_iter().map(from_h264).collect()),
            #[cfg(feature = "hevc")]
            Decoder::Hevc(d) => Ok(d.decode(data, pts).map_err(|e| Error::Malformed(e.to_string()))?.into_iter().map(from_hevc).collect()),
        }
    }

    fn flush(&mut self) -> Vec<Frame> {
        match self {
            #[cfg(feature = "h264")]
            Decoder::H264(d) => d.flush().into_iter().map(from_h264).collect(),
            #[cfg(feature = "hevc")]
            Decoder::Hevc(d) => d.flush().into_iter().map(from_hevc).collect(),
        }
    }
}

#[cfg(feature = "h264")]
fn from_h264(p: filmcraft_h264::Picture) -> Frame {
    Frame {
        width: p.width as usize,
        height: p.height as usize,
        chroma_width: p.chroma_width as usize,
        chroma_height: p.chroma_height as usize,
        bit_depth: 8,
        y: yuv::Plane::U8(p.y),
        u: yuv::Plane::U8(p.u),
        v: yuv::Plane::U8(p.v),
        y_stride: p.y_stride,
        uv_stride: p.uv_stride,
        pts: p.pts,
        color: Color {
            full_range: p.color.full_range,
            primaries: u16::from(p.color.primaries),
            transfer: u16::from(p.color.transfer),
            matrix: u16::from(p.color.matrix),
        },
    }
}

#[cfg(feature = "hevc")]
fn from_hevc(p: craft_video::hevc::decode::Picture) -> Frame {
    use craft_video::hevc::decode::Plane;
    let plane = |p: Plane| match p {
        Plane::U8(v) => yuv::Plane::U8(v),
        Plane::U16(v) => yuv::Plane::U16(v),
    };
    Frame {
        width: p.width as usize,
        height: p.height as usize,
        chroma_width: p.chroma_width as usize,
        chroma_height: p.chroma_height as usize,
        bit_depth: u8::try_from(p.bit_depth).unwrap_or(0),
        y: plane(p.y),
        u: plane(p.u),
        v: plane(p.v),
        y_stride: p.y_stride,
        uv_stride: p.uv_stride,
        pts: p.pts,
        color: Color {
            full_range: p.color.full_range,
            primaries: u16::from(p.color.primaries),
            transfer: u16::from(p.color.transfer),
            matrix: u16::from(p.color.matrix),
        },
    }
}

#[cfg(test)]
mod tests;
